use super::{Expr, Parser, Result, StoredTable, Table, Token, Type};
use crate::{Binding, DuckDbDialect, Tokenizer, random};
use std::sync::Arc;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Definition {
    slot: usize,
    sql: String,
    #[serde(default)]
    pub(crate) integer_division: Option<bool>,
}

struct Column {
    definition: Definition,
    dependencies: Vec<usize>,
}

// Bind dependencies before their dependents, independently of declaration order.
#[derive(Clone, Default)]
pub(super) struct Plan(Arc<[Column]>);

impl Parser {
    pub(super) fn generated_column(&mut self, slot: usize) -> Result<Definition> {
        if self.keyword("generated") {
            self.require("always")?;
        }
        self.require("as")?;
        self.expect(Token::LParen)?;
        let mut depth = 0;
        let mut parts = vec![];
        for token in self.tokens.by_ref() {
            match token {
                Token::LParen => depth += 1,
                Token::RParen if depth == 0 => {
                    self.keyword("virtual");
                    let definition = Definition {
                        slot,
                        sql: parts.join(" "),
                        integer_division: self.prepared_division,
                    };
                    // Validate syntax before any statement in this batch runs.
                    definition.parse()?;
                    return Ok(definition);
                }
                Token::RParen => depth -= 1,
                _ => {}
            }
            parts.push(render(&token));
        }
        Err("unfinished generated expression".into())
    }
}

fn render(token: &Token) -> String {
    match token {
        Token::SingleQuotedString(value) => format!("'{}'", value.replace('\'', "''")),
        Token::Word(word) if word.quote_style.is_some() => quote(&word.value),
        _ => token.to_string(),
    }
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl Definition {
    fn parse(&self) -> Result<(Expr, Vec<Token>, Vec<usize>)> {
        self.parse_with(Default::default())
    }

    fn parse_with(&self, random: random::Connection) -> Result<(Expr, Vec<Token>, Vec<usize>)> {
        let mut tokens = Tokenizer::new(&DuckDbDialect {}, &self.sql)
            .tokenize()
            .map_err(|e| e.to_string())?;
        tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
        let mut parser = Parser {
            tokens: tokens.clone().into_iter(),
            generated_refs: Some(vec![]),
            prepared_division: Some(self.integer_division.unwrap_or_default()),
            random,
            ..Default::default()
        };
        let expr = parser.expr(0, 0)?;
        if parser.peek() != &Token::EOF
            || !parser.inputs.is_empty()
            || !parser.lookups.is_empty()
            || parser.current_threads.is_some()
        {
            return Err("expected a scalar generated expression".into());
        }
        // The expression parser records identifier positions, not function names,
        // cast types or text literals with the same spelling.
        let refs = parser
            .generated_refs
            .unwrap()
            .into_iter()
            .map(|remaining| tokens.len() - remaining - 1)
            .collect();
        Ok((expr, tokens, refs))
    }
}

impl StoredTable {
    pub(super) fn bind_generated(&mut self, definitions: Vec<Definition>) -> Result<()> {
        self.generated = Plan::bind(definitions, &self.table.data.names, &mut self.table.types)?;
        Ok(())
    }

    pub(super) fn attach_generated(&self, bindings: &mut [Binding], random: &random::Connection) {
        // Use the original names inside definitions, even after a table or column alias.
        for column in self.generated.0.iter() {
            let slot = column.definition.slot;
            let mut dependencies = Vec::<Binding>::new();
            for &i in &column.dependencies {
                if !dependencies.iter().any(|b| b.slot == i) {
                    let mut binding = Binding::new(None, self.table.data.names[i].clone(), i);
                    binding.generated = bindings[i].generated.clone();
                    dependencies.push(binding);
                }
            }
            bindings[slot].generated = Some(Arc::new(Reference {
                definition: column.definition.clone(),
                dependencies,
                random: random.clone(),
            }));
        }
    }
}

// Each use, including a nested reference, gets a fresh expression and random stream.
pub(crate) struct Reference {
    definition: Definition,
    dependencies: Vec<Binding>,
    random: random::Connection,
}

impl Binding {
    pub(crate) fn expression(
        names: &[Binding],
        slot: usize,
        offset: usize,
        columns: &[Type],
    ) -> Result<Expr> {
        let binding = names
            .get(slot)
            .filter(|b| b.slot == slot)
            .or_else(|| names.iter().find(|b| b.slot == slot));
        let Some(reference) = binding.and_then(|b| b.generated.as_ref()) else {
            return Ok(Expr::Slot(offset + slot));
        };
        let (mut expr, _, _) = reference.definition.parse_with(reference.random.clone())?;
        let start = offset + slot - reference.definition.slot;
        expr.bind_scope(
            &reference.dependencies,
            &mut [],
            start,
            columns.len(),
            columns,
        )?;
        Ok(Expr::Cast(Box::new(expr), columns[offset + slot]))
    }
}

impl Plan {
    fn bind(definitions: Vec<Definition>, names: &[String], types: &mut [Type]) -> Result<Self> {
        if definitions.is_empty() {
            return Ok(Self::default());
        }
        if definitions.len() == types.len() {
            return Err("a table needs at least one physical column".into());
        }
        let bindings: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, name)| crate::Binding::new(None, name.clone(), i))
            .collect();
        let mut pending = Vec::new();
        let mut ready = vec![true; names.len()];
        for definition in definitions {
            ready[definition.slot] = false;
            let (expr, tokens, refs) = definition.parse()?;
            let mut dependencies = vec![];
            for i in refs {
                let Token::Word(word) = &tokens[i] else {
                    unreachable!()
                };
                if tokens.get(i + 1) == Some(&Token::Period) {
                    return Err("qualified columns are not allowed in generated expressions".into());
                }
                dependencies.push(
                    names
                        .iter()
                        .position(|n| n.eq_ignore_ascii_case(&word.value))
                        .ok_or_else(|| format!("unknown column {}", word.value))?,
                );
            }
            pending.push((
                Column {
                    definition,
                    dependencies,
                },
                expr,
            ));
        }
        let mut ordered = vec![];
        let mut depth = vec![0usize; names.len()];
        let mut size = vec![0usize; names.len()];
        while !pending.is_empty() {
            let Some(i) = pending
                .iter()
                .position(|(c, _)| c.dependencies.iter().all(|&d| ready[d]))
            else {
                return Err("circular dependency between generated columns".into());
            };
            let (column, mut expr) = pending.swap_remove(i);
            let slot = column.definition.slot;
            // Bound both recursion and repeated references before expanding a DAG.
            depth[slot] = 1 + column
                .dependencies
                .iter()
                .map(|&i| depth[i])
                .max()
                .unwrap_or(0);
            size[slot] = column
                .dependencies
                .iter()
                .fold(column.definition.sql.len(), |n, &i| {
                    n.saturating_add(size[i])
                });
            if depth[slot] > 64 || size[slot] > 1_048_576 {
                return Err("generated expression expansion limit".into());
            }
            expr.bind_scope(&bindings, &mut [], 0, types.len(), types)?;
            if types[slot] == Type::Null {
                types[slot] = match expr.ty(types) {
                    Type::Null => Type::Int,
                    Type::Mixed => return Err("ambiguous generated column type".into()),
                    ty => ty,
                };
            }
            ready[slot] = true;
            ordered.push(column);
        }
        Ok(Self(ordered.into()))
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().map(|c| c.definition.slot)
    }
    pub(super) fn depends_on(&self, slot: usize) -> bool {
        self.0.iter().any(|c| c.dependencies.contains(&slot))
    }

    pub(super) fn contains(&self, slot: usize) -> bool {
        self.0.iter().any(|c| c.definition.slot == slot)
    }

    pub(super) fn definitions(&self) -> Vec<Definition> {
        self.0.iter().map(|c| c.definition.clone()).collect()
    }

    pub(super) fn validate<'a>(
        &self,
        bindings: &[Binding],
        types: &[Type],
        rows: impl Iterator<Item = &'a crate::Row> + Clone,
        updates: Option<&[(usize, Expr)]>,
    ) -> Result<()> {
        if self.is_empty() || rows.clone().next().is_none() {
            return Ok(());
        }
        let mut changed = vec![updates.is_none(); types.len()];
        if let Some(updates) = updates {
            for (slot, _) in updates {
                changed[*slot] = true;
            }
            for column in self.0.iter() {
                changed[column.definition.slot] = column.dependencies.iter().any(|&d| changed[d]);
            }
        }
        for (slot, needed) in changed.into_iter().enumerate() {
            if needed && bindings[slot].generated.is_some() {
                let expr = Binding::expression(bindings, slot, 0, types)?;
                expr.initialize_random();
                for row in rows.clone() {
                    expr.eval(row).map_err(|e| {
                        format!("Constraint Error: Incorrect value for generated column: {e}")
                    })?;
                }
            }
        }
        Ok(())
    }
}

impl StoredTable {
    pub(super) fn rename_dependencies(&mut self, slot: usize, name: &str) -> Result<()> {
        if !self.generated.depends_on(slot) {
            return Ok(());
        }
        let mut definitions = self.generated.definitions();
        for (definition, column) in definitions.iter_mut().zip(self.generated.0.iter()) {
            let (_, tokens, refs) = definition.parse()?;
            let mut parts: Vec<_> = tokens.iter().map(render).collect();
            for (index, &dep) in refs.into_iter().zip(&column.dependencies) {
                if dep == slot {
                    parts[index] = quote(name);
                }
            }
            definition.sql = parts.join(" ");
        }
        let mut names = self.table.data.names.clone();
        names[slot] = name.into();
        self.generated = Plan::bind(definitions, &names, &mut self.table.types)?;
        Ok(())
    }

    pub(super) fn drop_columns(&mut self, slot: usize, cascade: bool) -> Result<()> {
        let mut remove = vec![false; self.table.types.len()];
        remove[slot] = true;
        let mut definitions = vec![];
        for column in self.generated.0.iter() {
            let i = column.definition.slot;
            if column.dependencies.iter().any(|&d| remove[d]) {
                if !cascade {
                    return Err("Cannot drop column: column is a dependency of 1 or more generated column(s)".into());
                }
                remove[i] = true;
            }
            if !remove[i] {
                definitions.push(column.definition.clone());
            }
        }
        if remove
            .iter()
            .enumerate()
            .all(|(i, &drop)| drop || self.generated.contains(i))
        {
            return Err("cannot drop last column".into());
        }
        if self.constraints.iter().any(|key| key.indexes(slot)) {
            return Err("cannot drop a key column".into());
        }
        for def in &mut definitions {
            def.slot -= remove[..def.slot].iter().filter(|&&r| r).count();
        }
        // Rebind against the smaller schema before touching stored rows.
        let mut schema = Table::default();
        for (i, &drop) in remove.iter().enumerate() {
            if !drop {
                schema.types.push(self.table.types[i]);
                schema.data.names.push(self.table.data.names[i].clone());
            }
        }
        self.generated = Plan::bind(definitions, &schema.data.names, &mut schema.types)?;
        for (i, &drop) in remove.iter().enumerate().rev() {
            if drop {
                self.constraints.retain_mut(|key| key.drop_column(i));
                self.table.data.names.remove(i);
                self.table.types.remove(i);
                self.defaults.remove(i);
                self.column_names.remove(i);
                self.default_sql.remove(i);
                for row in &mut self.table.data.rows {
                    row.remove(i);
                }
            }
        }
        Ok(())
    }
}

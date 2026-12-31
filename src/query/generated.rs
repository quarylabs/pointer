use super::{Expr, Parser, Result, StoredTable, Table, Token, Type, Value};
use crate::{DuckDbDialect, Tokenizer};
use std::{borrow::Cow, sync::Arc};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Definition {
    slot: usize,
    sql: String,
}

struct Column {
    definition: Definition,
    dependencies: Vec<usize>,
    expr: Expr,
}

// Evaluation order is independent of the declaration slots used by every row.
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
        let mut tokens = Tokenizer::new(&DuckDbDialect {}, &self.sql)
            .tokenize()
            .map_err(|e| e.to_string())?;
        tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
        let mut parser = Parser {
            tokens: tokens.clone().into_iter(),
            generated_refs: Some(vec![]),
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

    pub(super) fn generated_scan(&self, schema_only: bool) -> Result<Cow<'_, Table>> {
        if self.generated.is_empty() || schema_only {
            return Ok(Cow::Borrowed(&self.table));
        }
        if self.table.data.rows.len() > super::MAX_PRODUCT_ROWS {
            return Err("cross product limit".into());
        }
        let mut table = self.table.clone();
        for row in &mut table.data.rows {
            self.generated.fill(row, &table.types)?;
        }
        Ok(Cow::Owned(table))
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
            pending.push(Column {
                definition,
                dependencies,
                expr,
            });
        }
        let mut ordered = vec![];
        while !pending.is_empty() {
            let Some(i) = pending
                .iter()
                .position(|c| c.dependencies.iter().all(|&d| ready[d]))
            else {
                return Err("circular dependency between generated columns".into());
            };
            let mut column = pending.swap_remove(i);
            let slot = column.definition.slot;
            column.expr.bind(&bindings, types)?;
            if types[slot] == Type::Null {
                types[slot] = match column.expr.ty(types) {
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

    pub(super) fn fill(&self, row: &mut [Value], types: &[Type]) -> Result<()> {
        for column in self.0.iter() {
            let slot = column.definition.slot;
            row[slot] = column
                .expr
                .eval(row)
                .and_then(|v| v.cast(types[slot]))
                .map_err(|e| {
                    format!("Constraint Error: Incorrect value for generated column: {e}")
                })?;
        }
        Ok(())
    }

    pub(super) fn read<'a>(&self, row: &'a [Value], types: &[Type]) -> Result<Cow<'a, [Value]>> {
        let mut result = Cow::Borrowed(row);
        if !self.is_empty() {
            self.fill(result.to_mut(), types)?;
        }
        Ok(result)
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

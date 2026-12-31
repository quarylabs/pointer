use super::{
    Catalog, MAX_PRODUCT_ROWS, NameMode, Parser, Query, Relation, Result, StoredTable, Table, Term,
    Token, Type, Value,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Clone)]
pub(super) struct Cte {
    name: String,
    columns: Vec<String>,
    query: Query,
    recursive: bool,
}

impl Parser {
    pub(super) fn with_clause(&mut self, depth: u8) -> Result<Vec<Cte>> {
        let mut definitions = vec![];
        if !self.keyword("with") {
            return Ok(definitions);
        }
        let recursive = self.keyword("recursive");
        let mut names = HashSet::new();
        loop {
            let name = self.ident()?;
            if !names.insert(name.clone()) {
                return Err(format!("Duplicate CTE name {name}"));
            }
            let columns = self.column_aliases()?;
            self.require("as")?;
            // Both hints use the same materializing executor.
            if self.keyword("not") {
                self.require("materialized")?;
            } else {
                self.keyword("materialized");
            }
            self.expect(Token::LParen)?;
            let query = self.query(depth + 1)?;
            self.expect(Token::RParen)?;
            definitions.push(Cte {
                name,
                columns,
                query,
                recursive,
            });
            if !self.eat(Token::Comma) {
                return Ok(definitions);
            }
        }
    }
}

// Use the strongest naming requirement across all consumers of a CTE.
#[derive(Default)]
struct Sources {
    names: HashMap<String, NameMode>,
}

impl Sources {
    fn add(&mut self, name: String, mode: NameMode) {
        let current = self.names.entry(name).or_default();
        *current = (*current).max(mode);
    }

    fn extend(&mut self, other: Self) {
        for (name, mode) in other.names {
            self.add(name, mode);
        }
    }
}

impl Query {
    // Walk backwards so a definition can only use earlier bindings. Nested
    // queries contribute just their free names, not names they shadow.
    fn source_names(terms: &[Term], mode: NameMode) -> Sources {
        let mut names = Sources::default();
        for term in terms {
            if let Term::Grouped(q) = term {
                names.extend(q.dependencies(mode).0);
            } else if let Term::Select { sources, .. } = term {
                for chain in sources {
                    for source in
                        std::iter::once(&chain.first).chain(chain.joins.iter().map(|j| &j.1))
                    {
                        match &source.relation {
                            Relation::Table(name) => {
                                names.add(name.clone(), mode);
                            }
                            Relation::Derived(q) => names.extend(q.dependencies(mode).0),
                            Relation::Range(..)
                            | Relation::Autocomplete(_)
                            | Relation::Csv(_)
                            | Relation::DatabaseSize => {}
                        }
                    }
                }
            }
        }
        names
    }

    fn dependencies(&self, inherited: NameMode) -> (Sources, Vec<(usize, NameMode)>) {
        self.dependencies_for(&self.terms, &self.inputs, inherited.max(self.name_mode))
    }

    fn dependencies_for(
        &self,
        terms: &[Term],
        inputs: &[super::membership::Input],
        mode: NameMode,
    ) -> (Sources, Vec<(usize, NameMode)>) {
        let mut sources = Self::source_names(terms, mode);
        for input in inputs {
            sources.extend(input.query.dependencies(NameMode::Folded).0);
        }
        let mut used = vec![];
        for (index, cte) in self.ctes.iter().enumerate().rev() {
            if let Some(required) = sources.names.remove(&cte.name) {
                used.push((index, required));
                let (mut inputs, _) = cte.query.dependencies(required);
                if cte.recursive && cte.query.terms.len() > 1 && cte.query.ctes.is_empty() {
                    inputs.names.remove(&cte.name);
                    // Only the recursive member shadows an outer seed with the same name.
                    inputs.extend(Self::source_names(
                        &cte.query.terms[..1],
                        required.max(cte.query.name_mode),
                    ));
                    for input in &cte.query.inputs[..cte.query.anchor_inputs] {
                        inputs.extend(input.query.dependencies(NameMode::Folded).0);
                    }
                }
                sources.extend(inputs);
            }
        }
        (sources, used)
    }
}

impl Catalog {
    pub(super) fn with_scope(&self, q: &mut Query, catalog: &Catalog) -> Result<Self> {
        // Catalog clones share the original tables. Bindings never enter the
        // transaction or replace the target of an INSERT.
        let mut scope = self.clone();
        let (_, mut used) = q.dependencies(NameMode::Folded);
        for (index, mut cte) in std::mem::take(&mut q.ctes).into_iter().enumerate() {
            if let Some(&(next, mode)) = used.last()
                && next == index
            {
                used.pop();
                let name = cte.name.clone();
                cte.query.name_mode = cte.query.name_mode.max(mode);
                let table = cte.evaluate(&scope, catalog)?;
                scope.bind_cte(name, table);
            }
        }
        Ok(scope)
    }

    fn bind_cte(&mut self, name: String, table: Table) {
        let defaults = vec![(Value::Null, None); table.types.len()];
        self.tables.insert(
            name.clone(),
            Arc::new(StoredTable::new(name, table, defaults)),
        );
    }
}

impl Cte {
    fn evaluate(mut self, scope: &Catalog, catalog: &Catalog) -> Result<Table> {
        let recursive = self.recursive
            && self.query.terms.len() > 1
            && self
                .query
                .dependencies_for(
                    &self.query.terms[1..],
                    &self.query.inputs[self.query.anchor_inputs..],
                    self.query.name_mode,
                )
                .0
                .names
                .contains_key(&self.name);
        let step = if recursive {
            if self.query.terms.len() != 2
                || !self.query.ctes.is_empty()
                || !self.query.order.is_empty()
                || self.query.limit.is_some()
                || self.query.offset.is_some()
            {
                return Err("expected anchor UNION ALL recursive member".into());
            }
            let member = self.query.terms.pop().unwrap();
            let mut inputs = std::mem::take(&mut self.query.inputs).into_vec();
            let mut step_inputs = inputs.split_off(self.query.anchor_inputs);
            for input in &mut step_inputs {
                input.set_fallback_scope(0);
            }
            self.query.inputs = inputs.into();
            Some(Query {
                terms: vec![member],
                inputs: step_inputs.into(),
                membership: self.query.membership,
                name_mode: self.query.name_mode,
                ..Query::default()
            })
        } else {
            None
        };
        let disambiguate = self.query.name_mode == NameMode::Selector;
        let mut result = scope.scoped_query(self.query, catalog, super::Destination::Read, None)?;
        let names = &mut result.data.names;
        if self.columns.len() > names.len() {
            return Err("too many column aliases".into());
        }
        names[..self.columns.len()].clone_from_slice(&self.columns);
        if disambiguate {
            super::columns::unique_names(names);
        }
        let Some(step) = step else {
            result.promote_wide_doubles()?;
            return Ok(result);
        };

        for ty in &mut result.types {
            if *ty == Type::Null {
                *ty = Type::Int;
            }
        }
        Table::cast_rows(&result.types, &mut result.data.rows)?;
        let mut local = scope.clone();
        let mut frontier = result.clone();
        for _ in 0..10_000 {
            // Each reference reads only the preceding iteration, never the
            // accumulated output. An anti join can emit rows even on an empty anchor.
            local.bind_cte(self.name.clone(), frontier);
            let mut next =
                local.scoped_query(step.clone(), catalog, super::Destination::Insert, None)?;
            if next.types.len() != result.types.len() {
                return Err("UNION width mismatch".into());
            }
            if next.data.rows.is_empty() {
                return Ok(result);
            }
            if result.data.rows.len() + next.data.rows.len() > MAX_PRODUCT_ROWS {
                return Err("recursive CTE row limit".into());
            }
            Table::cast_rows(&result.types, &mut next.data.rows)?;
            next.types.clone_from(&result.types);
            next.data.names.clone_from(&result.data.names);
            result.data.rows.extend_from_slice(&next.data.rows);
            frontier = next;
        }
        Err("recursive CTE iteration limit".into())
    }
}

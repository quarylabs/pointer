use super::{Catalog, MAX_PRODUCT_ROWS, Parser, Query, Relation, Result, Table, Term, Token, Type};
use std::{collections::HashSet, sync::Arc};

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

impl Query {
    // Walk backwards so a definition can only use earlier bindings. Nested
    // queries contribute just their free names, not names they shadow.
    fn source_names(terms: &[Term], inspected: &mut HashSet<String>) -> HashSet<String> {
        let mut names = HashSet::new();
        for term in terms {
            if let Term::Describe(name, _) = term {
                inspected.insert(name.clone());
            }
            if let Term::Select { sources, .. } = term {
                for chain in sources {
                    for source in
                        std::iter::once(&chain.first).chain(chain.joins.iter().map(|j| &j.1))
                    {
                        match &source.relation {
                            Relation::Table(name, _) => {
                                names.insert(name.clone());
                            }
                            Relation::Derived(q) => {
                                names.extend(q.dependencies_for(&q.terms, inspected).0)
                            }
                            Relation::Range(..) | Relation::DatabaseSize => {}
                        }
                    }
                }
            }
        }
        names
    }

    pub(super) fn dependencies(&self) -> (HashSet<String>, Vec<usize>) {
        // DESCRIBE always targets the catalog, even under a same-named CTE.
        let mut inspected = HashSet::new();
        let (mut names, used) = self.dependencies_for(&self.terms, &mut inspected);
        names.extend(inspected);
        (names, used)
    }

    fn dependencies_for(
        &self,
        terms: &[Term],
        inspected: &mut HashSet<String>,
    ) -> (HashSet<String>, Vec<usize>) {
        let mut names = Self::source_names(terms, inspected);
        let mut used = vec![];
        for (index, cte) in self.ctes.iter().enumerate().rev() {
            if names.remove(&cte.name) {
                used.push(index);
                let (mut inputs, _) = cte.query.dependencies_for(&cte.query.terms, inspected);
                if cte.recursive && cte.query.terms.len() > 1 && cte.query.ctes.is_empty() {
                    inputs.remove(&cte.name);
                    // Only the recursive member shadows an outer seed with the same name.
                    inputs.extend(Self::source_names(&cte.query.terms[..1], inspected));
                }
                names.extend(inputs);
            }
        }
        (names, used)
    }
}

impl Catalog {
    pub(super) fn with_scope(&self, q: &mut Query, catalog: &Catalog) -> Result<Self> {
        // Catalog clones share the original tables. Bindings never enter the
        // transaction or replace the target of an INSERT.
        let mut scope = self.clone();
        let (_, mut used) = q.dependencies();
        for (index, cte) in std::mem::take(&mut q.ctes).into_iter().enumerate() {
            if used.last() == Some(&index) {
                used.pop();
                let name = cte.name.clone();
                let table = cte.evaluate(&scope, catalog)?;
                scope.bind_cte(name, table);
            }
        }
        Ok(scope)
    }

    fn bind_cte(&mut self, name: String, table: Table) {
        self.ctes.insert(name, Arc::new(table));
    }
}

impl Cte {
    fn evaluate(mut self, scope: &Catalog, catalog: &Catalog) -> Result<Table> {
        let recursive = self.recursive
            && self.query.terms.len() > 1
            && self
                .query
                .dependencies_for(&self.query.terms[1..], &mut HashSet::new())
                .0
                .contains(&self.name);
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
            Some(Query {
                terms: vec![member],
                ..Query::default()
            })
        } else {
            None
        };
        let mut result = scope.scoped_query(self.query, catalog, false)?;
        let names = &mut result.data.names;
        if self.columns.len() > names.len() {
            return Err("too many column aliases".into());
        }
        names[..self.columns.len()].clone_from_slice(&self.columns);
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
            let mut next = local.scoped_query(step.clone(), catalog, true)?;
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

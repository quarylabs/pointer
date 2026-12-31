use super::{
    Catalog, MAX_PRODUCT_ROWS, Output, Parser, PendingAppend, Query, Relation, Result, StoredTable,
    Table, Term, Token, Type, Value, membership::Input, mutation::Delete,
};
use std::{collections::HashSet, sync::Arc};

#[derive(Clone)]
pub(super) struct Cte {
    name: String,
    columns: Vec<String>,
    body: Body,
    recursive: bool,
}

#[derive(Clone)]
enum Body {
    Query(Query),
    Delete(Delete, Vec<Input>),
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
            let body = if self.keyword("delete") {
                if recursive {
                    return Err("Recursive CTEs with DML statements are not supported".into());
                }
                if depth != 0 {
                    return Err("data-modifying statement must be at the top level".into());
                }
                let start = self.inputs.len();
                let delete = self.delete_clause(true)?;
                if delete.target != name && names.contains(&delete.target) {
                    return Err("Can only delete from base table".into());
                }
                Body::Delete(delete, self.inputs.split_off(start))
            } else {
                Body::Query(self.query(depth + 1)?)
            };
            self.expect(Token::RParen)?;
            definitions.push(Cte {
                name,
                columns,
                body,
                recursive,
            });
            if !self.eat(Token::Comma) {
                return Ok(definitions);
            }
        }
    }
}

impl Query {
    pub(super) fn has_delete(&self) -> bool {
        self.ctes
            .iter()
            .any(|cte| matches!(cte.body, Body::Delete(..)))
    }

    // A reader of the target needs the post-delete table. Otherwise we can
    // project both slices and defer the edit until the normal transaction flush.
    pub(super) fn can_stage_delete(&self, batch: &PendingAppend) -> bool {
        matches!(&*self.ctes, [Cte { body: Body::Delete(delete, inputs), .. }]
            if inputs.is_empty() && batch.can_delete(&delete.target)
                && !self.dependencies().0.contains(&delete.target))
    }

    // Walk backwards so a definition can only use earlier bindings. Nested
    // queries contribute just their free names, not names they shadow.
    fn source_names(terms: &[Term]) -> HashSet<String> {
        let mut names = HashSet::new();
        for term in terms {
            if let Term::Grouped(q) = term {
                names.extend(q.dependencies().0);
            } else if let Term::Select { sources, .. } = term {
                for chain in sources {
                    for source in
                        std::iter::once(&chain.first).chain(chain.joins.iter().map(|j| &j.1))
                    {
                        match &source.relation {
                            Relation::Table(name) => {
                                names.insert(name.clone());
                            }
                            Relation::Derived(q) => names.extend(q.dependencies().0),
                            Relation::Range(..)
                            | Relation::Tokenize(_)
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

    fn dependencies(&self) -> (HashSet<String>, Vec<usize>) {
        self.dependencies_for(&self.terms, &self.inputs)
    }

    fn dependencies_for(
        &self,
        terms: &[Term],
        inputs: &[super::membership::Input],
    ) -> (HashSet<String>, Vec<usize>) {
        let mut names = Self::source_names(terms);
        for input in inputs {
            names.extend(input.query.dependencies().0);
        }
        let mut used = vec![];
        for (index, cte) in self.ctes.iter().enumerate().rev() {
            let referenced = names.remove(&cte.name);
            if let Body::Delete(_, inputs) = &cte.body {
                used.push(index);
                for input in inputs {
                    names.extend(input.query.dependencies().0);
                }
            } else if referenced && let Body::Query(query) = &cte.body {
                used.push(index);
                let (mut inputs, _) = query.dependencies();
                if cte.recursive && query.terms.len() > 1 && query.ctes.is_empty() {
                    inputs.remove(&cte.name);
                    // Only the recursive member shadows an outer seed with the same name.
                    inputs.extend(Self::source_names(&query.terms[..1]));
                    for input in &query.inputs[..query.anchor_inputs] {
                        inputs.extend(input.query.dependencies().0);
                    }
                }
                names.extend(inputs);
            }
        }
        (names, used)
    }
}

impl Catalog {
    pub(super) fn pending_delete_query(
        &self,
        mut q: Query,
        batch: &mut PendingAppend,
    ) -> Result<Output> {
        let cte = std::mem::take(&mut q.ctes).into_vec().pop().unwrap();
        let Body::Delete(delete, _) = cte.body else {
            unreachable!()
        };
        let mut table = batch.stage_delete(self, delete)?;
        rename_columns(&mut table, &cte.columns)?;
        let mut scope = self.clone();
        scope.bind_cte(cte.name, table);
        Ok(scope
            .scoped_query(q, self, super::Destination::Read, None)?
            .data)
    }

    pub(super) fn delete_query(&mut self, mut q: Query) -> Result<Output> {
        // Publish only after every CTE and the outer query have succeeded.
        let mut staged = self.clone();
        let scope = self.with_scope(&mut q, self, Some(&mut staged))?;
        let result = scope.scoped_query(q, &staged, super::Destination::Read, None)?;
        *self = staged;
        Ok(result.data)
    }

    pub(super) fn with_scope(
        &self,
        q: &mut Query,
        catalog: &Catalog,
        mut writes: Option<&mut Catalog>,
    ) -> Result<Self> {
        let mut scope = self.clone();
        let (_, mut used) = q.dependencies();
        for (index, cte) in std::mem::take(&mut q.ctes).into_iter().enumerate() {
            if used.last() != Some(&index) {
                continue;
            }
            used.pop();
            let catalog = writes.as_deref().unwrap_or(catalog);
            let table = match cte.body {
                Body::Query(query) => {
                    query.evaluate_cte(&cte.name, cte.columns, cte.recursive, &scope, catalog)?
                }
                Body::Delete(delete, inputs) => {
                    for input in inputs {
                        input.materialize(&scope, catalog)?;
                    }
                    let staged = writes
                        .as_deref_mut()
                        .ok_or("data-modifying statement must be at the top level")?;
                    let target = delete.target.clone();
                    let mut stored = staged
                        .tables
                        .get(&target)
                        .cloned()
                        .ok_or_else(|| format!("unknown table {target}"))?;
                    if stored.batch.is_some() {
                        Arc::make_mut(&mut stored).expand(0)?;
                    }
                    let (indices, mut table) = stored.delete_returning(delete, &[])?;
                    rename_columns(&mut table, &cte.columns)?;
                    if !indices.is_empty() {
                        Arc::make_mut(&mut stored).delete(indices)?;
                        staged.tables.insert(target.clone(), stored.clone());
                        scope.tables.insert(target, stored);
                    }
                    table
                }
            };
            scope.bind_cte(cte.name, table);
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

fn rename_columns(table: &mut Table, columns: &[String]) -> Result<()> {
    let names = &mut table.data.names;
    if columns.len() > names.len() {
        return Err("too many column aliases".into());
    }
    names[..columns.len()].clone_from_slice(columns);
    Ok(())
}

impl Query {
    fn evaluate_cte(
        mut self,
        name: &str,
        columns: Vec<String>,
        recursive: bool,
        scope: &Catalog,
        catalog: &Catalog,
    ) -> Result<Table> {
        let recursive = recursive
            && self.terms.len() > 1
            && self
                .dependencies_for(&self.terms[1..], &self.inputs[self.anchor_inputs..])
                .0
                .contains(name);
        let step = if recursive {
            if self.terms.len() != 2
                || !self.ctes.is_empty()
                || !self.order.is_empty()
                || self.limit.is_some()
                || self.offset.is_some()
            {
                return Err("expected anchor UNION ALL recursive member".into());
            }
            let member = self.terms.pop().unwrap();
            let mut inputs = std::mem::take(&mut self.inputs).into_vec();
            let mut step_inputs = inputs.split_off(self.anchor_inputs);
            for input in &mut step_inputs {
                input.set_fallback_scope(0);
            }
            self.inputs = inputs.into();
            Some(Query {
                terms: vec![member],
                inputs: step_inputs.into(),
                membership: self.membership,
                ..Query::default()
            })
        } else {
            None
        };
        let mut result = scope.scoped_query(self, catalog, super::Destination::Read, None)?;
        rename_columns(&mut result, &columns)?;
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
            local.bind_cte(name.to_owned(), frontier);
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

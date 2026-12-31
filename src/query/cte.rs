use super::{
    Catalog, Expr, Item, MAX_PRODUCT_ROWS, Parser, Query, Relation, Result, StoredTable, Table,
    Term, Token, Type, Value,
};
use std::{collections::HashSet, sync::Arc};

#[derive(Clone)]
pub(super) struct Cte {
    name: String,
    columns: Vec<String>,
    query: Query,
    recursive: bool,
    materialized: bool,
    pub(super) has_sequence: bool,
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
            let materialized = if self.keyword("not") {
                self.require("materialized")?;
                false
            } else {
                self.keyword("materialized")
            };
            self.expect(Token::LParen)?;
            let outer_sequence = std::mem::take(&mut self.cte_sequence);
            let query = self.query(depth + 1)?;
            self.expect(Token::RParen)?;
            definitions.push(Cte {
                name,
                columns,
                query,
                recursive,
                materialized,
                has_sequence: self.cte_sequence,
            });
            self.cte_sequence |= outer_sequence;
            if !self.eat(Token::Comma) {
                return Ok(definitions);
            }
        }
    }
}

// Independent conjuncts reserve streams before the sequence projection,
// even when grouping or ranking prevents moving the filter itself.
fn reserve_filter_streams(expr: &Expr) -> bool {
    if expr.all_nodes(&|e| {
        !matches!(
            e,
            Expr::Column(..) | Expr::Scalar(_) | Expr::Sequence(..) | Expr::SetSeed(..)
        )
    }) && expr.is_volatile()
    {
        expr.initialize_random();
        return true;
    }
    if let Expr::And(left, right) = expr {
        reserve_filter_streams(left);
        reserve_filter_streams(right);
    }
    false
}

impl Query {
    // A single-use CTE can filter before projecting its sequence values
    // only when the predicate needs none of those projected columns.
    fn sequence_filter(&mut self) {
        let dynamic = self.has_dynamic_page();
        if let [cte] = self.ctes.as_mut()
            && cte.has_sequence
            && !cte.recursive
            && let [
                Term::Select {
                    sources, filter, ..
                },
            ] = self.terms.as_mut_slice()
            && let [from] = sources.as_slice()
            && from.joins.is_empty()
            && matches!(&from.first.relation, Relation::Table(name) if name == &cte.name)
            && let Some(predicate) = filter
        {
            if cte.materialized {
                // Sorting and scalar pagination build the materialized input
                // before the consumer initializes its filter streams.
                if self.inputs.is_empty()
                    && self.order.is_empty()
                    && !self.limit.iter().chain(&self.offset).any(|count| {
                        matches!(count, super::RowCount::Expression(expr) if !expr.1.is_empty())
                    })
                {
                    predicate.initialize_random();
                }
                return;
            }
            if cte.query.limit.is_some()
                || cte.query.offset.is_some()
                || !self.inputs.iter().all(|input| {
                    input.projected.is_some()
                        && matches!(input.inline_projection(), Some(Expr::Literal(_)))
                })
            {
                return;
            }
            if !reserve_filter_streams(predicate) {
                return;
            }
            if !dynamic
                && cte.query.sort_exprs.is_empty()
                && cte.query.ctes.is_empty()
                && cte.query.inputs.is_empty()
                && let [
                    Term::Select {
                        items,
                        sources,
                        distinct: false,
                        group: None,
                        qualify,
                        filter: inner,
                    },
                ] = cte.query.terms.as_mut_slice()
                && qualify.is_none()
                && inner.as_ref().is_none_or(|expr| !expr.is_volatile())
                && (sources.is_empty()
                    || matches!(sources.as_slice(), [source] if source.joins.is_empty()
                    && matches!(source.first.relation, Relation::Table(_) | Relation::Range(..))))
                && items.iter().all(|item| match item {
                    Item::Window(window, _) => window.keys.is_empty(),
                    Item::Aggregate(..) => false,
                    _ => true,
                })
            {
                if items.iter().any(|item| matches!(item, Item::Window(..))) {
                    // Keep every input for ranking; filter only before the sequence projection.
                    *qualify = filter.take().map(super::Qualify::from_filter);
                } else if let Some(earlier) = inner.take() {
                    *inner = filter
                        .take()
                        .map(|later| Expr::And(Box::new(earlier), Box::new(later)));
                } else {
                    *inner = filter.take();
                }
            }
        }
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
        let page_inputs = self
            .limit
            .iter()
            .chain(&self.offset)
            .flat_map(|count| match count {
                super::RowCount::Expression(expr) => expr.1.as_slice(),
                super::RowCount::Literal(_) => &[],
            });
        for input in inputs.iter().chain(page_inputs) {
            names.extend(input.query.dependencies().0);
        }
        let mut used = vec![];
        for (index, cte) in self.ctes.iter().enumerate().rev() {
            if names.remove(&cte.name) {
                used.push(index);
                let (mut inputs, _) = cte.query.dependencies();
                if cte.recursive && cte.query.terms.len() > 1 && cte.query.ctes.is_empty() {
                    inputs.remove(&cte.name);
                    // Only the recursive member shadows an outer seed with the same name.
                    inputs.extend(Self::source_names(&cte.query.terms[..1]));
                    for input in &cte.query.inputs[..cte.query.anchor_inputs] {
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
    pub(super) fn with_scope(&self, q: &mut Query, catalog: &Catalog) -> Result<Self> {
        // Catalog clones share the original tables. Bindings never enter the
        // transaction or replace the target of an INSERT.
        let mut scope = self.clone();
        if !self.schema_only {
            q.sequence_filter();
        }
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
        let defaults = vec![(Arc::new(super::Expr::Literal(Value::Null)), None); table.types.len()];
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
                )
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
                ..Query::default()
            })
        } else {
            None
        };
        let mut result = scope.scoped_query(self.query, catalog, super::Destination::Read, None)?;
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
            let mut next =
                local.scoped_query(step.clone(), catalog, super::Destination::Insert(&[]), None)?;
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

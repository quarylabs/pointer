use super::{ReferenceClause, RowReference};
use crate::query::{Catalog, Condition, Item, Join, Query, Relation, Source, Term};
use crate::{Binding, Expr, Result};
use std::borrow::Cow;

#[derive(Clone)]
struct Names<'a> {
    catalog: &'a Catalog,
    ctes: Vec<(String, Option<Vec<String>>)>,
}

impl Names<'_> {
    fn with_ctes(&self, query: &Query) -> Cow<'_, Self> {
        if query.ctes.is_empty() {
            return Cow::Borrowed(self);
        }
        let mut names = self.clone();
        for index in query.dependencies().1.into_iter().rev() {
            let cte = &query.ctes[index];
            let columns = cte.query.output_names(&names).and_then(|mut columns| {
                columns
                    .get_mut(..cte.columns.len())?
                    .clone_from_slice(&cte.columns);
                Some(columns)
            });
            names.ctes.push((cte.name.clone(), columns));
        }
        Cow::Owned(names)
    }

    fn table(&self, name: &str) -> Option<Vec<String>> {
        for (cte, columns) in self.ctes.iter().rev() {
            if cte == name {
                return columns.clone();
            }
        }
        Some(self.catalog.tables.get(name)?.table.data.names.clone())
    }
}

// PREPARE must not evaluate expressions or require parameter values. Resolve only
// names, with the inner FROM taking precedence over the containing SELECT.
impl Query {
    pub(crate) fn has_row_inputs(&self) -> bool {
        self.inputs
            .iter()
            .any(|input| input.multi_column || input.query.has_row_inputs())
    }

    pub(crate) fn check_row_inputs(&self, catalog: &Catalog) -> Result<()> {
        if !self.has_row_inputs() {
            return Ok(());
        }
        self.check_inputs(&Names {
            catalog,
            ctes: Default::default(),
        })
    }

    fn output_names(&self, names: &Names) -> Option<Vec<String>> {
        self.terms
            .first()?
            .output_names(&names.with_ctes(self), true)
    }

    fn check_inputs(&self, names: &Names) -> Result<()> {
        let names = names.with_ctes(self);
        for input in &self.inputs {
            input.query.check_inputs(&names)?;
            if input.multi_column
                && let Some(outer) = self
                    .terms
                    .get(input.term)
                    .and_then(|t| t.scope(&names, input.on, Scope::Outer))
            {
                input.query.check_references(&names, &|reference| {
                    matches!(
                        Binding::lookup(&outer, &reference.qualifier, &reference.name),
                        Ok(Some(_))
                    )
                })?;
            }
        }
        Ok(())
    }

    fn has_sort_name(&self, names: &Names, name: &str) -> bool {
        self.terms.iter().any(|term| match term {
            Term::Grouped(query) => query.has_sort_name(&names.with_ctes(query), name),
            _ => term.output_names(names, false).is_some_and(|columns| {
                columns
                    .iter()
                    .any(|column| column.eq_ignore_ascii_case(name))
            }),
        })
    }

    fn check_references(&self, names: &Names, outer: &dyn Fn(&RowReference) -> bool) -> Result<()> {
        let names = names.with_ctes(self);
        for term in &self.terms {
            if let Term::Grouped(query) = term {
                query.check_references(&names, outer)?;
            }
        }
        for group in self
            .references
            .chunk_by(|a, b| a.term == b.term && a.on == b.on)
        {
            let term = &self.terms[group[0].term];
            let Some(local) = term.scope(&names, group[0].on, Scope::Local) else {
                continue;
            };
            for reference in group {
                if reference.clause == ReferenceClause::Order
                    && reference.qualifier.is_none()
                    && self.has_sort_name(&names, &reference.name)
                {
                    continue;
                }
                if reference.unresolved(&local) && outer(reference) {
                    return Err(match reference.clause {
                            ReferenceClause::Page => "Binder Error: Correlated columns not supported in LIMIT/OFFSET",
                            _ => "Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported",
                        }.into());
                }
            }
        }
        for input in &self.inputs {
            if let Some(local) = self
                .terms
                .get(input.term)
                .and_then(|t| t.scope(&names, input.on, Scope::Local))
            {
                input.query.check_references(&names, &|reference| {
                    reference.unresolved(&local) && outer(reference)
                })?;
            }
        }
        Ok(())
    }
}

impl RowReference {
    fn unresolved(&self, scope: &[Binding]) -> bool {
        matches!(
            Binding::lookup(scope, &self.qualifier, &self.name),
            Ok(None)
        )
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Local,
    Outer,
}

impl Term {
    fn scope(
        &self,
        names: &Names,
        on: Option<(usize, usize)>,
        mode: Scope,
    ) -> Option<Vec<Binding>> {
        let mut scope = vec![];
        if let Term::Select { sources, .. } = self {
            for (chain_index, chain) in sources.iter().enumerate() {
                if on.is_some_and(|(index, _)| index != chain_index) {
                    continue;
                }
                let chain_start = scope.len();
                chain.first.extend_scope(names, &mut scope, mode)?;
                for (index, (kind, source, condition)) in chain.joins.iter().enumerate() {
                    // ON sees the right side before semi/anti joins discard it.
                    if on == Some((chain_index, index)) {
                        source.extend_scope(names, &mut scope, mode)?;
                        return Some(scope);
                    }
                    if matches!(kind, Join::Semi | Join::Anti) {
                        continue;
                    }
                    let start = scope.len();
                    source.extend_scope(names, &mut scope, mode)?;
                    if matches!(condition, Condition::Natural) {
                        let (left, right) = scope.split_at_mut(start);
                        for column in right {
                            if left[chain_start..].iter().any(|b| {
                                b.visible.is_some() && b.name.eq_ignore_ascii_case(&column.name)
                            }) {
                                column.visible = None;
                            }
                        }
                    }
                    if let Condition::Using(keys) = condition
                        && start != scope.len()
                    {
                        for key in keys {
                            let (index, _) = Binding::using_key(&scope[start..], key).ok()?;
                            scope[start + index].visible = None;
                        }
                    }
                }
            }
        }
        Some(scope)
    }

    fn output_names(&self, names: &Names, include_generated: bool) -> Option<Vec<String>> {
        match self {
            Term::Values(rows) => Some(
                (0..rows.first()?.len())
                    .map(|i| format!("col{i}"))
                    .collect(),
            ),
            Term::Grouped(q) => q.output_names(names),
            Term::Select { items, .. } => {
                let mut output = vec![];
                for item in items {
                    match item {
                        Item::Expression(_, Some(name))
                        | Item::Aggregate(_, Some(name))
                        | Item::Window(_, Some(name)) => output.push(name.to_ascii_lowercase()),
                        Item::Expression(Expr::Column(_, name), None) => output.push(name.clone()),
                        Item::Star | Item::QualifiedStar(_) => {
                            let qualifier = match item {
                                Item::QualifiedStar(q) => Some(q.clone()),
                                _ => None,
                            };
                            for binding in self.scope(names, None, Scope::Local)? {
                                if binding.resolve(&qualifier).is_some() {
                                    output.push(binding.name);
                                }
                            }
                        }
                        // Synthetic labels are not aliases in this SELECT's ORDER BY.
                        _ if include_generated => output.push(format!("expr{}", output.len())),
                        _ => {}
                    }
                }
                Some(output)
            }
            _ => None,
        }
    }
}

impl Source {
    fn extend_scope(&self, names: &Names, scope: &mut Vec<Binding>, mode: Scope) -> Option<()> {
        // An unknown inner schema could shadow an outer name. An unknown
        // outer schema need not discard bindings from other join operands.
        let Some(names) = self.column_names(names) else {
            return matches!(mode, Scope::Outer).then_some(());
        };
        for (index, name) in names.into_iter().enumerate() {
            scope.push(Binding::new(
                self.qualifier().map(str::to_owned),
                self.columns.get(index).cloned().unwrap_or(name),
                scope.len(),
            ));
        }
        Some(())
    }
    fn column_names(&self, names: &Names) -> Option<Vec<String>> {
        Some(match &self.relation {
            Relation::Table(name) => names.table(name)?,
            Relation::Derived(q) => q.output_names(names)?,
            Relation::Range(kind, ..) => vec![kind.name().to_owned()],
            Relation::Autocomplete(_) => crate::query::autocomplete::column_names(),
            Relation::Csv(scan) => scan.declared_names()?,
            Relation::DatabaseSize => crate::query::storage::database_size_names(),
        })
    }
}

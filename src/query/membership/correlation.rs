use crate::query::{Catalog, Item, Query, Relation, Source, Term};
use crate::{Binding, Expr, Result};

// PREPARE must not evaluate expressions or require parameter values. Resolve only
// names, with the inner FROM taking precedence over the containing SELECT.
impl Query {
    pub(crate) fn has_row_inputs(&self) -> bool {
        self.inputs
            .iter()
            .any(|input| input.multi_column || input.query.has_row_inputs())
    }

    pub(crate) fn check_row_inputs(&self, catalog: &Catalog) -> Result<()> {
        for input in &self.inputs {
            input.query.check_row_inputs(catalog)?;
            if input.multi_column
                && let Some(outer) = self.terms.get(input.term).and_then(|t| t.scope(catalog))
                && input.query.references_outer(catalog, &outer)
            {
                return Err("Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported".into());
            }
        }
        Ok(())
    }

    fn references_outer(&self, catalog: &Catalog, outer: &[Binding]) -> bool {
        self.terms.iter().zip(&self.references).any(|(term, refs)| {
            if let Term::Grouped(query) = term {
                return query.references_outer(catalog, outer);
            }
            let Some(local) = term.scope(catalog) else {
                return false;
            };
            refs.iter().any(|(qualifier, name)| {
                matches!(Binding::lookup(&local, qualifier, name), Ok(None))
                    && matches!(Binding::lookup(outer, qualifier, name), Ok(Some(_)))
            })
        })
    }
}

impl Term {
    fn scope(&self, catalog: &Catalog) -> Option<Vec<Binding>> {
        let mut scope = vec![];
        if let Term::Select { sources, .. } = self {
            for chain in sources {
                chain.first.extend_scope(catalog, &mut scope)?;
                for (_, source, _) in &chain.joins {
                    source.extend_scope(catalog, &mut scope)?;
                }
            }
        }
        Some(scope)
    }

    fn output_names(&self, catalog: &Catalog) -> Option<Vec<String>> {
        match self {
            Term::Values(rows) => Some(
                (0..rows.first()?.len())
                    .map(|i| format!("col{i}"))
                    .collect(),
            ),
            Term::Grouped(q) => q.terms.first()?.output_names(catalog),
            Term::Select { items, .. } => {
                let mut names = vec![];
                for item in items {
                    match item {
                        Item::Expression(_, Some(name))
                        | Item::Aggregate(_, Some(name))
                        | Item::Window(_, Some(name)) => names.push(name.to_ascii_lowercase()),
                        Item::Expression(Expr::Column(_, name), None) => names.push(name.clone()),
                        Item::Star | Item::QualifiedStar(_) => {
                            for binding in self.scope(catalog)? {
                                if matches!(item, Item::Star)
                                    || matches!(item, Item::QualifiedStar(q) if binding.table.as_ref() == Some(q))
                                {
                                    names.push(binding.name);
                                }
                            }
                        }
                        _ => names.push(format!("expr{}", names.len())),
                    }
                }
                Some(names)
            }
            _ => None,
        }
    }
}

impl Source {
    fn extend_scope(&self, catalog: &Catalog, scope: &mut Vec<Binding>) -> Option<()> {
        let names = match &self.relation {
            Relation::Table(name) => catalog.tables.get(name)?.table.data.names.clone(),
            Relation::Derived(q) => q.terms.first()?.output_names(catalog)?,
            Relation::Range(kind, ..) => vec![kind.name().to_owned()],
            Relation::Autocomplete(_) => crate::query::autocomplete::column_names(),
            Relation::Csv(scan) => scan.declared_names()?,
            Relation::DatabaseSize => return None,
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
}

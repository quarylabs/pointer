use super::{
    Aggregate, AggregateKind, Catalog, Expr, Prepared, Probe, Query, Result, Type, Value,
    combined_scope,
};
use crate::query::{Item, Relation, Term, check_union_size};
use crate::{Binding, Row};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

pub(crate) struct Plan {
    name: Binding,
    aggregate: Aggregate,
    arms: Vec<Arm>,
    limit: usize,
    unused: bool,
    remaining: Arc<AtomicUsize>,
}

#[derive(Clone)]
struct Arm {
    names: Vec<Binding>,
    columns: Vec<Type>,
    rows: Arc<Vec<Row>>,
    filter: Option<Expr>,
    projection: Expr,
}

#[derive(Clone)]
pub(super) struct Bound {
    arms: Vec<Arm>,
    ty: Type,
    remaining: Option<Arc<AtomicUsize>>,
}

pub(super) fn supported(query: &Query) -> bool {
    let [
        Term::Select {
            items,
            sources,
            filter: None,
            group: None,
            qualify: None,
            distinct: false,
        },
    ] = query.terms.as_slice()
    else {
        return false;
    };
    let [source] = sources.as_slice() else {
        return false;
    };
    let Relation::Derived(input) = &source.first.relation else {
        return false;
    };
    query.inputs.is_empty()
        && query.order.is_empty()
        && query.offset.is_none()
        && matches!(
            items.as_slice(),
            [Item::Aggregate(
                Aggregate {
                    kind: AggregateKind::Sum,
                    distinct: false,
                    ..
                },
                _
            )]
        )
        && source.joins.is_empty()
        && source.first.columns.len() <= 1
        && input.inputs.is_empty()
        && input.order.is_empty()
        && input.limit.is_none()
        && input.offset.is_none()
        && input.terms.len() > 1
        && input.terms.iter().all(|term| {
            matches!(term,
                Term::Select { items, group: None, qualify: None, distinct: false, .. }
                if matches!(items.as_slice(), [Item::Expression(..)]))
        })
}

impl Plan {
    pub(super) fn prepare(
        scope: &Catalog,
        catalog: &Catalog,
        mut query: Query,
        limit: usize,
        unused: bool,
        remaining: Arc<AtomicUsize>,
    ) -> Result<Prepared> {
        let Some(Term::Select {
            mut items,
            mut sources,
            ..
        }) = query.terms.pop()
        else {
            unreachable!()
        };
        let Some(Item::Aggregate(aggregate, _)) = items.pop() else {
            unreachable!()
        };
        let source = sources.pop().unwrap().first;
        let Relation::Derived(mut input) = source.relation else {
            unreachable!()
        };
        let derived;
        let scope = if input.ctes.is_empty() {
            scope
        } else {
            derived = scope.with_scope(&mut input, catalog)?;
            &derived
        };
        let mut name = source.columns.into_iter().next();
        let mut arms = Vec::new();
        for term in input.terms {
            let Term::Select {
                mut items,
                sources,
                filter,
                ..
            } = term
            else {
                unreachable!()
            };
            let Some(Item::Expression(projection, alias)) = items.pop() else {
                unreachable!()
            };
            name.get_or_insert_with(|| {
                alias
                    .map(|a| a.to_ascii_lowercase())
                    .unwrap_or_else(|| match &projection {
                        Expr::Column(_, n) => n.clone(),
                        _ => "expr0".into(),
                    })
            });
            let scan = scope.scan_sources(sources, catalog)?;
            arms.push(Arm {
                names: scan.names,
                columns: scan.columns,
                rows: Arc::new(scan.rows.into_owned()),
                filter,
                projection,
            });
        }
        let plan = Self {
            name: Binding::new(source.alias, name.unwrap(), 0),
            aggregate,
            arms,
            limit,
            unused,
            remaining,
        };
        if let Ok(local) = plan.bind(&[], &[], 0) {
            return Prepared::scalar(
                local.ty(),
                if unused {
                    // Discard only the SUM projection, not its input query.
                    if limit != 0
                        && let Some(input) = &local.union
                    {
                        input.visit(&[], |_| Ok(()))?;
                    }
                    Value::Null
                } else {
                    local.eval(&[])?
                },
            );
        }
        Ok(Prepared::Union(Box::new(plan)))
    }

    pub(super) fn bind(&self, outer: &[Binding], types: &[Type], offset: usize) -> Result<Probe> {
        let mut arms = self.arms.clone();
        let mut ty = Type::Null;
        // Each arm sees its own FROM and the enclosing row, never the
        // derived table's output alias or a sibling arm's bindings.
        for arm in &mut arms {
            let (scope, columns) = combined_scope(&arm.names, &arm.columns, outer, types, offset);
            for expr in arm.filter.iter_mut().chain([&mut arm.projection]) {
                expr.bind_scope(&scope, &mut [], 0, columns.len(), &columns)?;
            }
            ty = super::union_type(ty, arm.projection.ty(&columns));
        }
        if ty == Type::Mixed {
            return Err("incompatible IN input types".into());
        }
        if self.limit != 0 {
            for arm in &arms {
                for expr in arm.filter.iter().chain([&arm.projection]) {
                    expr.initialize_random();
                }
            }
        }
        let remaining = (!outer.is_empty()).then(|| self.remaining.clone());
        Probe {
            rows: Arc::default(),
            remaining: None,
            width: 1,
            filter: None,
            projection: vec![],
            limit: self.limit,
            skip_projection: self.unused,
            scalar_type: Some(Type::Null),
            aggregate: Some(Box::new(self.aggregate.clone())),
            union: Some(Bound {
                arms,
                ty,
                remaining,
            }),
        }
        .bound(std::slice::from_ref(&self.name), &[ty])
    }
}

impl Bound {
    pub(super) fn slots_match(&self, check: crate::SlotCheck<'_>) -> bool {
        self.arms.iter().all(|arm| {
            let width = arm.columns.len();
            arm.filter.iter().chain([&arm.projection]).all(|e| {
                e.slots_match(Some(crate::SlotCheck {
                    accept: &|i| i < width || (check.accept)(i - width),
                    usage: check.usage,
                }))
            })
        })
    }

    pub(super) fn reduce(
        &self,
        outer: &[Value],
        mut kind: AggregateKind,
        arg: &Expr,
        result_type: Type,
    ) -> Result<Value> {
        let mut state = Value::Null;
        self.visit(outer, |row| {
            let value = arg.eval(row)?;
            if value != Value::Null {
                kind.update(&mut state, value, result_type, row, 0)?;
            }
            Ok(())
        })?;
        Ok(state)
    }

    fn visit(&self, outer: &[Value], mut visit: impl FnMut(&[Value]) -> Result<()>) -> Result<()> {
        let mut count = 0;
        let mut joined = vec![];
        for arm in &self.arms {
            if let Some(remaining) = &self.remaining {
                remaining
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        n.checked_sub(arm.rows.len())
                    })
                    .map_err(|_| "cross product limit")?;
            }
            for local in arm.rows.iter() {
                joined.clear();
                joined.extend_from_slice(local);
                joined.extend_from_slice(outer);
                if let Some(filter) = &arm.filter
                    && !filter.matches_filter(&joined, true)?
                {
                    continue;
                }
                check_union_size(count, 1)?;
                count += 1;
                let row = [super::coerce(arm.projection.eval(&joined)?, self.ty)?];
                visit(&row)?;
            }
        }
        Ok(())
    }
}

use super::extend_scope;
use crate::query::{
    Catalog, Condition, FromItem, Input, Item, Join, Query, Relation, Source, Term,
    validate_star_sources,
};
use crate::{Binding, Expr, Result, Type, Value};
use std::{borrow::Cow, sync::Arc};

#[derive(Clone)]
enum Scan {
    Fixed(Arc<Input<'static>>),
    Derived(Box<Select>),
}

#[derive(Clone)]
struct Chain {
    first: Scan,
    joins: Vec<(Join, Scan, Condition)>,
}

#[derive(Clone)]
pub(super) struct Select {
    sources: Vec<Chain>,
    filter: Option<Expr>,
    pending: Option<Box<super::Pending>>,
    items: Arc<Vec<Item>>,
    projection: Vec<Expr>,
    schema: Input<'static>,
    limit: usize,
    alias: Option<String>,
    aliases: Vec<String>,
    width: usize,
    derived: bool,
    unused: bool,
}

impl Scan {
    fn prepare(scope: &Catalog, catalog: &Catalog, source: Source, unused: bool) -> Result<Self> {
        match source.relation {
            Relation::Derived(q) if Select::supported(&q) => {
                let mut select = Select::prepare(scope, catalog, q, unused)?;
                select.derived = true;
                select.alias = source.alias;
                select.aliases = source.columns;
                select.fold(scope.schema_only)
            }
            _ => Ok(Self::Fixed(Arc::new(
                scope
                    .scan(
                        catalog,
                        source,
                        &mut None,
                        if unused {
                            super::Destination::exists()
                        } else {
                            super::Destination::Read
                        },
                        vec![],
                    )?
                    .into_owned(),
            ))),
        }
    }

    fn bind(&mut self, names: &[Binding], types: &[Type]) -> Result<Input<'static>> {
        match self {
            Self::Fixed(input) => Ok(Input {
                names: input.names.clone(),
                columns: input.columns.clone(),
                rows: Cow::Owned(vec![]),
            }),
            Self::Derived(select) => select.bind(names, types),
        }
    }

    fn eval(&self, outer: &[Value]) -> Result<Input<'_>> {
        match self {
            Self::Fixed(input) => Ok(Input {
                names: input.names.clone(),
                columns: input.columns.clone(),
                rows: Cow::Borrowed(&input.rows),
            }),
            Self::Derived(select) => select.eval(outer),
        }
    }

    fn slots_match(&self, allowed: crate::SlotCheck<'_>) -> bool {
        match self {
            Self::Fixed(_) => true,
            Self::Derived(select) => select.slots_match(allowed),
        }
    }
}

impl Select {
    fn supported(q: &Query) -> bool {
        if !q.order.is_empty() || q.offset.is_some() {
            return false;
        }
        match q.terms.as_slice() {
            [Term::Grouped(inner)] if q.inputs.is_empty() && q.limit.is_none() => {
                Self::supported(inner)
            }
            [
                Term::Select {
                    items,
                    group: None,
                    qualify: None,
                    distinct: false,
                    ..
                },
            ] => items.iter().all(|i| {
                matches!(
                    i,
                    Item::Expression(..) | Item::Star | Item::QualifiedStar(_)
                )
            }),
            _ => false,
        }
    }

    fn prepare(scope: &Catalog, catalog: &Catalog, mut q: Query, unused: bool) -> Result<Self> {
        if !scope.schema_only && q.guaranteed_empty() {
            let mut scope = scope.clone();
            scope.schema_only = true;
            return Self::prepare(&scope, catalog, q, unused);
        }
        if !q.ctes.is_empty() {
            let inner = scope.with_scope(&mut q, catalog)?;
            return Self::prepare(&inner, catalog, q, unused);
        }
        if let [Term::Grouped(inner)] = q.terms.as_mut_slice() {
            return Self::prepare(scope, catalog, std::mem::take(inner), unused);
        }
        let mut deferred = vec![];
        for mut input in q.inputs.into_vec() {
            input.unused |= unused && input.projected.is_some();
            if input.fallback_scope().is_some() {
                deferred.push(input);
            } else {
                input.materialize(scope, catalog)?;
            }
        }
        let Some(Term::Select {
            items,
            sources,
            filter,
            ..
        }) = q.terms.pop()
        else {
            unreachable!()
        };
        validate_star_sources(&items, &sources)?;
        let unused_source = unused
            && sources.len() == 1
            && sources[0].joins.is_empty()
            && filter.as_ref().is_none_or(|expr| {
                // Binding can narrow integer literals and expose overflow.
                let mut bound = expr.clone();
                expr.literal_expression()
                    && bound.bind(&[], &[]).is_ok()
                    && bound.constant_filter().is_some()
            })
            && items
                .iter()
                .all(|item| matches!(item, Item::Expression(expr, _) if expr.slots_match(None)));
        let mut chains = vec![];
        for FromItem { first, joins } in sources {
            let first = Scan::prepare(scope, catalog, first, unused_source)?;
            let joins = joins
                .into_iter()
                .map(|(kind, source, condition)| {
                    Ok((
                        kind,
                        Scan::prepare(scope, catalog, source, false)?,
                        condition,
                    ))
                })
                .collect::<Result<_>>()?;
            chains.push(Chain { first, joins });
        }
        let limit = q
            .limit
            .map(|n| n.count(usize::MAX, scope.schema_only))
            .transpose()?
            .unwrap_or(usize::MAX);
        Ok(Self {
            sources: chains,
            filter,
            pending: (!deferred.is_empty()).then(|| {
                Box::new(super::Pending {
                    source: scope.clone(),
                    catalog: catalog.clone(),
                    inputs: deferred,
                    error: None,
                })
            }),
            items: Arc::new(items),
            projection: vec![],
            schema: Input::default(),
            limit: if scope.schema_only { 0 } else { limit },
            alias: None,
            aliases: vec![],
            width: 0,
            derived: false,
            unused,
        })
    }

    // A local bind must not consume unresolved expressions needed for the outer bind.
    fn fold(self, schema_only: bool) -> Result<Scan> {
        let mut local = self.clone();
        let Ok(schema) = local.bind(&[], &[]) else {
            return Ok(Scan::Derived(Box::new(self)));
        };
        Ok(Scan::Fixed(Arc::new(if schema_only {
            schema
        } else {
            local.eval(&[])?
        })))
    }

    pub(super) fn bind(&mut self, names: &[Binding], types: &[Type]) -> Result<Input<'static>> {
        // Build the joined schema without any rows. Each derived input sees the
        // enclosing row, not its siblings or the NULLs introduced by their join.
        let mut input: Option<Input> = None;
        for chain in &mut self.sources {
            let mut left = chain.first.bind(names, types)?;
            for (kind, right, condition) in &mut chain.joins {
                left.join(*kind, right.bind(names, types)?, condition.clone())?;
            }
            if let Some(input) = &mut input {
                input.join(Join::Cross, left, Condition::Cross)?;
            } else {
                input = Some(left);
            }
        }
        let Input {
            names: mut scope,
            mut columns,
            ..
        } = input.unwrap_or_default();
        self.width = columns.len();
        let mut expanded = vec![];
        for item in self.items.iter() {
            match item {
                Item::Expression(x, alias) => {
                    expanded.push((x.clone(), alias.as_ref().map(|a| a.to_ascii_lowercase())))
                }
                Item::Star | Item::QualifiedStar(_) => {
                    let qualifier = if let Item::QualifiedStar(t) = item {
                        Some(t.clone())
                    } else {
                        None
                    };
                    let start = expanded.len();
                    for b in &scope {
                        if let Some(slot) = b.resolve(&qualifier) {
                            expanded.push((Expr::Slot(slot), Some(b.name.clone())));
                        }
                    }
                    if expanded.len() == start {
                        return Err("star requires a source".into());
                    }
                }
                _ => unreachable!(),
            }
        }
        extend_scope(&mut scope, names, self.width);
        columns.extend_from_slice(types);
        if let Some(mut pending) = self.pending.take() {
            pending.resolve(&scope, &columns)?;
        }
        if let Some(filter) = &mut self.filter {
            filter.bind(&scope, &columns)?;
        }
        if self.aliases.len() > expanded.len() {
            return Err("too many column aliases".into());
        }
        let mut output = Input::default();
        for (i, (mut expr, alias)) in expanded.into_iter().enumerate() {
            let name = self
                .aliases
                .get(i)
                .cloned()
                .or(alias)
                .unwrap_or_else(|| match &expr {
                    Expr::Column(_, n) => n.clone(),
                    _ => format!("expr{i}"),
                });
            expr.bind(&scope, &columns)?;
            output.names.push(Binding::new(self.alias.clone(), name, i));
            output.columns.push(expr.ty(&columns));
            self.projection.push(expr);
        }
        self.items = Arc::default();
        self.schema = output.clone();
        Ok(output)
    }

    pub(super) fn slots_match(&self, allowed: crate::SlotCheck<'_>) -> bool {
        if self.limit == 0 && !matches!(allowed.usage, crate::SlotUsage::Bound) {
            return true;
        }
        let local = Some(crate::SlotCheck {
            accept: &|i| i < self.width || (allowed.accept)(i - self.width),
            usage: allowed.usage,
        });
        self.sources.iter().all(|chain| {
            chain.first.slots_match(allowed)
                && chain
                    .joins
                    .iter()
                    .all(|(_, scan, _)| scan.slots_match(allowed))
        }) && self.filter.iter().all(|x| x.slots_match(local))
            && self.projection.iter().all(|expr| expr.slots_match(local))
    }

    pub(super) fn eval(&self, outer: &[Value]) -> Result<Input<'static>> {
        let mut input: Option<Input> = None;
        if self.limit == 0 {
            return Ok(self.schema.clone());
        }
        for chain in &self.sources {
            let mut left = chain.first.eval(outer)?;
            for (kind, right, condition) in &chain.joins {
                left.join(*kind, right.eval(outer)?, condition.clone())?;
            }
            if let Some(input) = &mut input {
                input.join(Join::Cross, left, Condition::Cross)?;
            } else {
                input = Some(left);
            }
        }
        let input = input.unwrap_or_else(|| Input {
            rows: Cow::Owned(vec![vec![]]),
            ..Input::default()
        });
        let mut row = Vec::with_capacity(self.width + outer.len());
        let mut rows = vec![];
        for inner in input.rows.iter() {
            row.clear();
            row.extend_from_slice(inner);
            row.extend_from_slice(outer);
            if let Some(filter) = &self.filter
                && !filter.matches_filter(&row, true)?
            {
                continue;
            }
            if self.unused {
                continue;
            }
            let values = self
                .projection
                .iter()
                .map(|expr| expr.eval(&row))
                .collect::<Result<_>>()?;
            if rows.len() < self.limit {
                rows.push(values);
            }
        }
        if self.derived {
            crate::query::promote_wide_doubles(&self.schema.columns, &mut rows)?;
        }
        let mut output = self.schema.clone();
        output.rows = Cow::Owned(rows);
        Ok(output)
    }
}

pub(super) enum ColumnData {
    Values(Type, Vec<Value>),
    Deferred(Box<Select>),
}
impl ColumnData {
    pub(super) fn new(scope: &Catalog, catalog: &Catalog, q: Query, unused: bool) -> Result<Self> {
        let (columns, rows) = if Select::supported(&q) {
            match Select::prepare(scope, catalog, q, unused)?.fold(scope.schema_only)? {
                Scan::Derived(select) => return Ok(Self::Deferred(select)),
                Scan::Fixed(input) => {
                    let input = Arc::unwrap_or_clone(input);
                    (input.columns, input.rows.into_owned())
                }
            }
        } else {
            let table = if unused {
                scope.scoped_query(q, catalog, super::Destination::exists(), None)?
            } else {
                scope.scoped_query(q, catalog, super::Destination::Read, None)?
            };
            (table.types, table.data.rows)
        };
        Ok(Self::Values(
            single(&columns)?,
            rows.into_iter().flatten().collect(),
        ))
    }
}

pub(super) fn single(columns: &[Type]) -> Result<Type> {
    let [ty] = columns else {
        return Err("IN query must return one column".into());
    };
    Ok(*ty)
}

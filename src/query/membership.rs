use super::{
    Aggregate, AggregateKind, Catalog, Destination, Expr, GroupKey, HashSet, Parser, Query,
    Reduction, Result, Token, Type, Value,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// Recursive members reuse the parsed expressions but refresh their inputs each iteration.
type Column = Arc<Mutex<Option<(Type, Vec<Value>)>>>;

pub(crate) type Subquery = Arc<Mutex<Option<Prepared>>>;

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Exists,
    Scalar,
}

#[derive(Clone)]
enum Target {
    Membership(Column),
    Subquery(Subquery, Kind, Arc<AtomicUsize>),
}

// Materialize sources once against the enclosing statement snapshot.
#[derive(Clone)]
pub(crate) struct Input {
    pub(super) query: Query,
    target: Target,
    pub(super) projected: Option<usize>,
    pub(crate) unused: bool,
    fallback: Option<(Arc<Fallback>, Option<usize>)>,
}

struct Fallback {
    ty: Type,
    columns: Vec<(Option<String>, String)>,
}

struct ProjectionScope<'a> {
    inputs: &'a [Input],
}

impl ProjectionScope<'_> {
    fn inferred_type(&self, expr: &Expr) -> Option<crate::InferredType> {
        use crate::InferredType;
        match expr {
            Expr::Literal(Value::Int(n)) => Some(InferredType::Literal(*n)),
            _ => self.projection_type(expr).map(InferredType::Typed),
        }
    }

    // Only infer types that are independent of source columns before binding.
    fn projection_type(&self, expr: &Expr) -> Option<Type> {
        use super::{Item, Term};
        match expr {
            Expr::Literal(v) => Some(v.ty()),
            Expr::Cast(_, ty) => Some(*ty),
            Expr::Neg(x) if x.literal_expression() => {
                // Evaluation before binding still uses INT for fitting literals.
                let ty = self.projection_type(x)?;
                let wider = x
                    .eval(&[])
                    .ok()
                    .and_then(|value| value.cast(ty).ok())
                    .as_ref()
                    .and_then(Expr::widened_negation);
                Some(wider.unwrap_or(ty))
            }
            Expr::Abs(x) | Expr::Neg(x) | Expr::NullIf(x, _) => self.projection_type(x),
            Expr::Case(case) => {
                let mut results = case.results();
                let first = self.inferred_type(results.next()?)?;
                results
                    .try_fold(first, |ty, result| {
                        Some(ty.combine(self.inferred_type(result)?))
                    })
                    .map(crate::InferredType::resolve)
            }
            Expr::Binary(l, op, r) => {
                let (left, right) = (self.inferred_type(l)?, self.inferred_type(r)?);
                let ty = Expr::binary_type(left.resolve(), op, right.resolve());
                Some(if ty.integer() {
                    left.combine(right).resolve()
                } else {
                    ty
                })
            }
            Expr::Subquery(cell) => {
                let nested = self
                    .inputs
                    .iter()
                    .find(|i| matches!(&i.target, Target::Subquery(c, Kind::Scalar, _) if Arc::ptr_eq(c, cell)))?;
                let [Term::Select { items, .. }] = nested.query.terms.as_slice() else {
                    return None;
                };
                let [Item::Expression(value, _)] = items.as_slice() else {
                    return None;
                };
                ProjectionScope {
                    inputs: &nested.query.inputs,
                }
                .projection_type(value)
            }
            _ => None,
        }
    }
}

impl Fallback {
    fn fits(&mut self, expr: &Expr, scope: &ProjectionScope<'_>) -> bool {
        match expr {
            Expr::Literal(v) if self.ty.integer() && v.integer().is_some() => {
                v.clone().cast(self.ty).is_ok()
            }
            Expr::Column(table, name) => {
                self.columns.push((table.clone(), name.clone()));
                true
            }
            Expr::Subquery(cell) => scope.inputs.iter().any(|input| {
                matches!(&input.target, Target::Subquery(c, Kind::Scalar, _) if Arc::ptr_eq(c, cell))
                    && input.inline_projection().is_some()
                    && scope
                        .projection_type(expr)
                        .is_some_and(|ty| self.ty.common(ty) == self.ty)
            }),
            Expr::Case(_) => scope
                .projection_type(expr)
                .is_some_and(|ty| self.ty.common(ty) == self.ty),
            _ if expr.literal_expression() => {
                let ty = scope.projection_type(expr).unwrap_or_else(|| expr.ty(&[]));
                self.ty.common(ty) == self.ty
            }
            Expr::Cast(_, ty) => self.ty.common(*ty) == self.ty,
            Expr::Abs(x) | Expr::Neg(x) => self.fits(x, scope),
            Expr::Binary(l, Token::Plus | Token::Minus | Token::Mul, r) if self.ty.integer() => {
                self.fits(l, scope) && self.fits(r, scope)
            }
            _ => false,
        }
    }
}

impl Input {
    pub(super) fn is_scalar(&self) -> bool {
        matches!(self.target, Target::Subquery(_, Kind::Scalar, _))
    }

    pub(super) fn is_membership(&self) -> bool {
        matches!(self.target, Target::Membership(_))
    }

    pub(super) fn folded_predicate(expr: &Expr, inputs: &[Self]) -> Option<bool> {
        match expr {
            Expr::And(l, r) => match (
                Self::folded_predicate(l, inputs),
                Self::folded_predicate(r, inputs),
            ) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            },
            Expr::Subquery(cell) => inputs
                .iter()
                .find(|i| matches!(&i.target, Target::Subquery(c, Kind::Scalar, _) if Arc::ptr_eq(c, cell)))?
                .inline_projection()?
                .constant_filter(),
            _ => expr.constant_filter(),
        }
    }

    fn inline_projection(&self) -> Option<&Expr> {
        use super::{Item, RowCount, Term};
        let constant_count = |count: &RowCount, null_value: usize| match count {
            RowCount::Literal(n) => Some(*n),
            RowCount::Expression(x) if x.literal_expression() => {
                match x.eval(&[]).ok()?.cast(Type::Int).ok()? {
                    Value::Int(n) => usize::try_from(n).ok(),
                    Value::Null => Some(null_value),
                    _ => None,
                }
            }
            _ => None,
        };
        let q = &self.query;
        if self.is_scalar()
            && q.order.is_empty()
            && match &q.limit {
                None => q.offset.is_none(),
                Some(limit) => {
                    constant_count(limit, usize::MAX) == Some(1)
                        && q.offset
                            .as_ref()
                            .is_none_or(|offset| constant_count(offset, 0) == Some(0))
                }
            }
            && let [
                Term::Select {
                    distinct: false,
                    sources,
                    items,
                    filter: None,
                    group: None,
                    qualify: None,
                },
            ] = q.terms.as_slice()
            && sources.is_empty()
            && let [Item::Expression(expr, _)] = items.as_slice()
        {
            Some(expr)
        } else {
            None
        }
    }

    pub(crate) fn prune_coalesce(
        all: &mut [Self],
        range: std::ops::Range<usize>,
        args: &[Expr],
        index: usize,
    ) {
        let inputs = &all[range.clone()];
        let arg = &args[index];
        // Arithmetic can be skipped in the argument itself, or in a scalar
        // projection inlined from a single dummy row.
        let projection = match arg {
            Expr::Subquery(_) if inputs.len() == 1 => inputs[0].inline_projection(),
            _ => Some(arg),
        };
        match projection {
            Some(
                Expr::Binary(
                    _,
                    Token::Plus
                    | Token::Minus
                    | Token::Mul
                    | Token::Div
                    | Token::DuckIntDiv
                    | Token::Mod,
                    _,
                )
                | Expr::Abs(_),
            ) => (),
            Some(Expr::Neg(x)) if x.literal_expression() => (),
            _ => return,
        }
        let scope = ProjectionScope { inputs };
        let Some(ty) = scope.projection_type(arg) else {
            return;
        };
        // Widening keeps the argument live. A lone leading integer literal
        // can instead adopt its width.
        let fits = |x: &Expr| {
            x.literal_expression()
                && ty.common(scope.projection_type(x).unwrap_or_else(|| x.ty(&[]))) == ty
        };
        let inline = match &args[..index] {
            [Expr::Literal(v)] if ty.integer() && v.integer().is_some() => {
                v.clone().cast(ty).is_ok()
            }
            prior => prior.iter().all(fits),
        };
        if !inline {
            return;
        }
        let mut fallback = Fallback {
            ty,
            columns: vec![],
        };
        let scope = ProjectionScope { inputs: all };
        if !args[index + 1..]
            .iter()
            .all(|arg| fallback.fits(arg, &scope))
        {
            return;
        }
        let fallback = (!fallback.columns.is_empty()).then(|| Arc::new(fallback));
        for input in &mut all[range] {
            input.unused |= fallback.is_none();
            input.fallback = fallback.clone().map(|f| (f, None));
        }
    }

    pub(super) fn set_fallback_scope(&mut self, term: usize) {
        if let Some((_, scope)) = &mut self.fallback {
            *scope = Some(term);
        }
    }

    pub(super) fn needs_fallback(&self) -> bool {
        self.fallback.is_some() && !self.unused
    }

    pub(super) fn fallback_scope(&self) -> Option<usize> {
        self.fallback.as_ref()?.1.filter(|_| !self.unused)
    }

    pub(super) fn resolve_fallback(
        &mut self,
        names: &[crate::Binding],
        types: &[Type],
    ) -> Result<()> {
        if let Some((fallback, _)) = self.fallback.take() {
            for (table, name) in &fallback.columns {
                let Some((_, slot)) = crate::Binding::lookup(names, table, name)? else {
                    return Ok(());
                };
                if fallback.ty.common(types[slot]) != fallback.ty {
                    return Ok(());
                }
            }
            self.unused = true;
        }
        Ok(())
    }

    pub(crate) fn materialize(self, scope: &Catalog, catalog: &Catalog) -> Result<()> {
        self.prepare(scope, catalog, false)
    }

    pub(super) fn prepare(self, scope: &Catalog, catalog: &Catalog, update: bool) -> Result<()> {
        let column = match self.target {
            Target::Subquery(cell, kind, remaining) => {
                let prepared = Prepared::new(
                    scope,
                    catalog,
                    self.query,
                    kind,
                    update,
                    self.unused,
                    remaining,
                )?;
                *cell.lock().unwrap() = Some(prepared);
                return Ok(());
            }
            Target::Membership(column) => column,
        };
        let table = if self.unused {
            scope.scoped_query(self.query, catalog, Destination::exists(), None)?
        } else {
            scope.scoped_query(self.query, catalog, Destination::Read, None)?
        };
        let [ty] = table.types.as_slice() else {
            return Err("IN query must return one column".into());
        };
        let data: Vec<_> = table.data.rows.into_iter().flatten().collect();
        *column.lock().unwrap() = Some((*ty, data));
        Ok(())
    }
}

#[derive(Clone)]
enum Candidates {
    Expressions(Vec<Expr>),
    List(Vec<Expr>, Type),
    Query(Column),
    Bound(HashSet<GroupKey>),
}

#[derive(Clone)]
pub(crate) struct Predicate {
    probe: Expr,
    candidates: Candidates,
    negated: bool,
    ty: Type,
}

impl Parser {
    pub(crate) fn starts_query(&self, offset: usize) -> bool {
        let tokens = self.tokens.as_slice();
        let mut first = offset;
        while tokens.get(first) == Some(&Token::LParen) {
            first += 1;
        }
        if !["select", "from", "values", "with"]
            .iter()
            .any(|k| self.at_keyword(first, k))
        {
            return false;
        }

        // Each leading group must contain a query, not a scalar expression
        // such as ((SELECT 1) + 2) or a list starting with (SELECT 1), ...
        let mut pos = first;
        for _ in offset..first {
            let mut depth = 0;
            while let Some(token) = tokens.get(pos) {
                pos += 1;
                match token {
                    Token::LParen => depth += 1,
                    Token::RParen if depth == 0 => break,
                    Token::RParen => depth -= 1,
                    Token::SemiColon => return false,
                    _ => {}
                }
            }
            if tokens.get(pos) != Some(&Token::RParen)
                && !["union", "except", "intersect", "order", "limit", "offset"]
                    .iter()
                    .any(|k| self.at_keyword(pos, k))
            {
                return false;
            }
        }
        true
    }

    fn nested_input(&mut self, depth: u8) -> Result<Query> {
        self.outer_depth += depth + 1;
        let windows = self.qualify_windows.take();
        let query = self.query(self.query_depth + 1)?;
        self.qualify_windows = windows;
        self.outer_depth -= depth + 1;
        self.expect(Token::RParen)?;
        Ok(query)
    }

    pub(crate) fn scalar_input(&mut self, depth: u8, exists: bool) -> Result<Expr> {
        let query = self.nested_input(depth)?;
        let cell = Subquery::default();
        let kind = if exists { Kind::Exists } else { Kind::Scalar };
        self.inputs.push(Input {
            query,
            target: Target::Subquery(
                cell.clone(),
                kind,
                Arc::new(AtomicUsize::new(super::MAX_PRODUCT_ROWS)),
            ),
            projected: None,
            unused: false,
            fallback: None,
        });
        Ok(Expr::Subquery(cell))
    }

    pub(crate) fn membership(&mut self, probe: Expr, depth: u8) -> Result<Expr> {
        let negated = self.keyword("not");
        self.require("in")?;
        let list = self.eat(Token::LBracket);
        if !list {
            self.expect(Token::LParen)?;
        }
        let candidates = if !list && self.starts_query(0) {
            let query = self.nested_input(depth)?;
            let column = Column::default();
            self.inputs.push(Input {
                query,
                target: Target::Membership(column.clone()),
                projected: None,
                unused: false,
                fallback: None,
            });
            Candidates::Query(column)
        } else {
            let end = if list { Token::RBracket } else { Token::RParen };
            let mut items = vec![];
            if self.peek() != &end {
                loop {
                    items.push(self.expr(0, depth + 1)?);
                    if !self.eat(Token::Comma) || self.peek() == &end {
                        break;
                    }
                }
            }
            self.expect(end)?;
            if list {
                Candidates::List(items, Type::Null)
            } else {
                Candidates::Expressions(items)
            }
        };
        Ok(Expr::In(Box::new(Predicate {
            probe,
            candidates,
            negated,
            ty: Type::Null,
        })))
    }
}

// VALUES combines rows in order, unlike the more permissive UNION and comparison casts.
pub(super) fn values_type(left: Type, expr: &Expr) -> Type {
    use Type::*;
    // A string literal can adopt an established type, but a leading string
    // establishes VARCHAR and an explicit VARCHAR never acts as a literal.
    if matches!(expr, Expr::Literal(Value::Text(_)))
        && (left.integer() || matches!(left, Float | Double | Bool))
    {
        return left;
    }
    if left.integer()
        && let Expr::Literal(Value::Int(n)) = expr
    {
        use crate::InferredType;
        return InferredType::Typed(left)
            .combine(InferredType::Literal(*n))
            .resolve();
    }
    typed_input(left, expr.ty(&[]))
}

// Unlike UNION and scalar tuples, typed inputs do not widen BOOLEAN to floats.
fn typed_input(left: Type, right: Type) -> Type {
    use Type::*;
    match (left, right) {
        (Bool, Float | Double) | (Float | Double, Bool) => Mixed,
        (a, b) => input_type(a, b),
    }
}

pub(super) fn union_type(left: Type, right: Type) -> Type {
    use Type::*;
    match (left, right) {
        (Text, t) | (t, Text) if !matches!(t, Mixed | TextList) => Text,
        _ => input_type(left, right),
    }
}

fn input_type(left: Type, right: Type) -> Type {
    use Type::*;
    match (left, right) {
        (Bool, t) | (t, Bool) if t.integer() || matches!(t, Float | Double) => t,
        (Float, t) | (t, Float) if t.integer() => Float,
        (a, b) => a.common(b),
    }
}

fn comparison_type(left: Type, right: Type) -> Result<Type> {
    comparison_with(left, right, typed_input)
}

fn comparison_with(left: Type, right: Type, common: fn(Type, Type) -> Type) -> Result<Type> {
    use Type::*;
    let ty = match (left, right) {
        (Null, t) | (t, Null) => t,
        (Text, t) | (t, Text) => t,
        (a, b) => common(a, b),
    };
    if ty == Mixed {
        return Err("incompatible IN types".into());
    }
    Ok(ty)
}

pub(super) fn coerce(value: Value, ty: Type) -> Result<Value> {
    match value {
        Value::Bool(b) if ty.integer() || matches!(ty, Type::Float | Type::Double) => {
            Value::Int(i32::from(b)).cast(ty)
        }
        Value::Text(s) if ty == Type::Bool => match s.to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "1" => Ok(Value::Bool(true)),
            "false" | "f" | "no" | "n" | "0" => Ok(Value::Bool(false)),
            _ => Err("invalid boolean cast".into()),
        },
        v => v.cast(ty),
    }
}

impl Predicate {
    pub(super) fn default_sql(&self) -> Result<String> {
        let (items, open, close) = match &self.candidates {
            Candidates::Expressions(xs) => (xs, "(", ")"),
            Candidates::List(xs, _) => (xs, "[", "]"),
            _ => return Err("subquery in DEFAULT".into()),
        };
        let args = items
            .iter()
            .map(Expr::default_sql)
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        let op = if self.negated { "NOT IN" } else { "IN" };
        Ok(format!(
            "({} {op} {open}{args}{close})",
            self.probe.default_sql()?
        ))
    }

    pub(crate) fn all_nodes(&self, check: &impl Fn(&Expr) -> bool) -> bool {
        self.probe.all_nodes(check)
            && match &self.candidates {
                Candidates::Query(_) | Candidates::Bound(_) => true,
                Candidates::Expressions(xs) | Candidates::List(xs, _) => {
                    xs.iter().all(|x| x.all_nodes(check))
                }
            }
    }

    pub(crate) fn bind(
        &mut self,
        mut bind: impl FnMut(&mut Expr) -> Result<()>,
        columns: &[Type],
    ) -> Result<()> {
        bind(&mut self.probe)?;
        let mut ty = self.probe.ty(columns);
        match &mut self.candidates {
            Candidates::Query(column) => {
                // A local bind can fail later and retry with the outer scope.
                let snapshot = column.lock().unwrap();
                let (other, values) = snapshot.as_ref().ok_or("unresolved IN query")?;
                let other = *other;
                if ty != Type::Null
                    && other != Type::Null
                    && (ty == Type::Text) != (other == Type::Text)
                    && !matches!(self.probe, Expr::Literal(Value::Text(_)))
                {
                    return Err("IN subquery requires an explicit cast".into());
                }
                ty = comparison_type(ty, other)?;
                let mut keys = HashSet::new();
                for value in values {
                    keys.insert(GroupKey::new(&coerce(value.clone(), ty)?));
                }
                drop(snapshot);
                self.candidates = Candidates::Bound(keys);
            }
            Candidates::Bound(_) => {
                return Ok(());
            }
            Candidates::List(xs, element) => {
                // List construction coerces literals before list_contains sees the probe.
                let mut has_strings = false;
                for x in xs {
                    bind(x)?;
                    if matches!(x, Expr::Literal(Value::Text(_))) {
                        has_strings = true;
                        continue;
                    }
                    let next = x.ty(columns);
                    if *element != Type::Null
                        && next != Type::Null
                        && (*element == Type::Text) != (next == Type::Text)
                    {
                        return Err("incompatible list elements".into());
                    }
                    *element = comparison_type(*element, next)?;
                }
                if *element == Type::Null && has_strings {
                    *element = Type::Text;
                }
                ty = comparison_type(ty, *element)?;
            }
            Candidates::Expressions(xs) => {
                for x in xs {
                    bind(x)?;
                    ty = comparison_with(ty, x.ty(columns), input_type)?;
                }
            }
        }
        self.ty = ty;
        Ok(())
    }

    pub(crate) fn eval(&self, row: &[Value], filter: bool) -> Result<Value> {
        let probe = coerce(self.probe.eval(row)?, self.ty)?;
        let (matched, unknown) = match &self.candidates {
            Candidates::Query(_) => return Err("unbound IN query".into()),
            Candidates::Bound(keys) => (
                probe != Value::Null && keys.contains(&GroupKey::new(&probe)),
                !keys.is_empty() && (probe == Value::Null || keys.contains(&GroupKey::Null)),
            ),
            Candidates::Expressions(xs) | Candidates::List(xs, _) => {
                let mut matched = false;
                let mut unknown = probe == Value::Null
                    && (!xs.is_empty() || matches!(self.candidates, Candidates::Expressions(_)));
                for x in xs {
                    let mut value = x.eval(row)?;
                    if let Candidates::List(_, element) = &self.candidates {
                        value = coerce(value, *element)?;
                    }
                    let value = coerce(value, self.ty)?;
                    if value == Value::Null {
                        // list_contains ignores NULL elements, unlike SQL IN (...).
                        unknown |= matches!(self.candidates, Candidates::Expressions(_));
                    } else if probe != Value::Null {
                        matched |= probe.compare(&value)?.is_eq();
                        // Constant probes and filters can stop at the first match.
                        if (filter || matches!(self.probe, Expr::Literal(_)))
                            && matched
                            && matches!(self.candidates, Candidates::Expressions(_))
                        {
                            break;
                        }
                    }
                }
                (matched, unknown)
            }
        };
        if !matched && unknown {
            Ok(Value::Null)
        } else {
            Ok(Value::Bool(matched != self.negated))
        }
    }
}

const TOO_MANY: &str = "More than one row returned by a subquery used as an expression";

// A COALESCE fallback can depend on a column in an enclosing probe.
// Keep its inputs intact until all their widths can be resolved together.
pub(crate) struct Pending {
    update: bool,
    source: Catalog,
    catalog: Catalog,
    inputs: Vec<Input>,
    error: Option<String>,
}

fn check_fallbacks(inputs: &[Input], names: &[crate::Binding]) -> Result<()> {
    for input in inputs {
        if let Some((fallback, _)) = &input.fallback {
            for (table, name) in &fallback.columns {
                crate::Binding::lookup(names, table, name)?
                    .ok_or_else(|| format!("unknown column {name}"))?;
            }
        }
    }
    Ok(())
}

fn resolve_inputs(
    update: bool,
    inputs: &mut Vec<Input>,
    source: &Catalog,
    catalog: &Catalog,
    names: &[crate::Binding],
    types: &[Type],
) -> Result<()> {
    for mut input in inputs.drain(..) {
        input.resolve_fallback(names, types)?;
        input.prepare(source, catalog, update)?;
    }
    Ok(())
}

mod union;

pub(crate) enum Prepared {
    Union(Box<union::Plan>),
    Constant(Expr),
    Select {
        names: Vec<crate::Binding>,
        columns: Vec<Type>,
        probe: Probe,
        pending: Option<Box<Pending>>,
    },
}

#[derive(Clone)]
pub(crate) struct Probe {
    rows: Arc<Vec<crate::Row>>,
    remaining: Option<Arc<AtomicUsize>>,
    width: usize,
    filter: Option<Expr>,
    projection: Vec<Expr>,
    limit: usize,
    scalar_type: Option<Type>,
    skip_projection: bool,
    aggregate: Option<Box<Aggregate>>,
    union: Option<union::Bound>,
}

fn supports_scalar_reduction(agg: &Aggregate) -> bool {
    matches!(agg.kind, AggregateKind::Min | AggregateKind::Max)
        || (!agg.distinct && matches!(agg.kind, AggregateKind::Reduce(Reduction::Avg { .. })))
}

impl Prepared {
    fn new(
        source: &Catalog,
        catalog: &Catalog,
        mut query: Query,
        kind: Kind,
        update: bool,
        unused: bool,
        remaining: Arc<AtomicUsize>,
    ) -> Result<Self> {
        use super::{Item, Term};
        // A LIMIT outside parentheses still limits the single aggregate row.
        let mut inner = &query;
        while let [Term::Grouped(group)] = inner.terms.as_slice() {
            inner = group;
        }
        let filtered_aggregate = matches!(inner.terms.as_slice(),
            [Term::Select { items, filter: Some(_), group: None, qualify: None, distinct: false, .. }]
            if matches!(items.as_slice(), [Item::Aggregate(agg, _)]
                if supports_scalar_reduction(agg)));
        let union_sum = kind == Kind::Scalar && union::supported(inner);
        let mut outer_limit = usize::MAX;
        let mut scope = std::borrow::Cow::Borrowed(source);
        loop {
            if !scope.schema_only && (outer_limit == 0 || query.guaranteed_empty()) {
                scope.to_mut().schema_only = true;
            }
            if !query.ctes.is_empty() {
                scope = std::borrow::Cow::Owned(scope.with_scope(&mut query, catalog)?);
            }
            if query.order.is_empty()
                && (query.limit.is_none()
                    || ((update || filtered_aggregate || union_sum) && kind == Kind::Scalar))
                && query.offset.is_none()
                && let [Term::Grouped(inner)] = query.terms.as_mut_slice()
            {
                for input in query.inputs.into_vec() {
                    input.prepare(&scope, catalog, update)?;
                }
                if let Some(limit) = query.limit {
                    outer_limit = outer_limit.min(limit.count(usize::MAX, scope.schema_only)?);
                }
                query = std::mem::take(inner.as_mut());
            } else {
                break;
            }
        }
        if union_sum && union::supported(&query) {
            let limit = query
                .limit
                .take()
                .map(|n| n.count(usize::MAX, scope.schema_only))
                .transpose()?
                .unwrap_or(usize::MAX)
                .min(outer_limit);
            if limit == 0 && !scope.schema_only {
                scope.to_mut().schema_only = true;
            }
            let limit = if scope.schema_only { 0 } else { limit };
            return union::Plan::prepare(&scope, catalog, query, limit, unused, remaining);
        }
        let source = scope.as_ref();
        // Keep the full executor for shapes where grouping or set operations
        // can change cardinality, or ORDER BY needs output-name resolution.
        let plain_select = match query.terms.as_slice() {
            [
                Term::Select {
                    items,
                    group: None,
                    qualify: None,
                    distinct: false,
                    ..
                },
            ] => match kind {
                Kind::Scalar => {
                    filtered_aggregate
                        || (update && matches!(items.as_slice(), [Item::Expression(..)]))
                }
                Kind::Exists => items.iter().all(|item| {
                    matches!(
                        item,
                        Item::Expression(..) | Item::Star | Item::QualifiedStar(_)
                    )
                }),
            },
            _ => false,
        };
        let skip_projection = unused || kind == Kind::Exists;
        if !plain_select || !query.order.is_empty() || query.offset.is_some() {
            let mut table = if skip_projection {
                source.scoped_query(query, catalog, Destination::exists(), None)?
            } else {
                source.scoped_query(query, catalog, Destination::Read, None)?
            };
            table.data.rows.truncate(outer_limit);
            if kind == Kind::Exists {
                return Ok(Self::Constant(Expr::Literal(Value::Bool(
                    !table.data.rows.is_empty(),
                ))));
            }
            let [ty] = table.types.as_slice() else {
                return Err("scalar subquery must return one column".into());
            };
            if !unused && table.data.rows.len() > 1 {
                return Err(TOO_MANY.into());
            }
            let value = table
                .data
                .rows
                .into_iter()
                .flatten()
                .next()
                .unwrap_or(Value::Null);
            return Self::scalar(*ty, value);
        }
        let mut deferred = vec![];
        for mut input in query.inputs.into_vec() {
            input.unused |= skip_projection && input.projected.is_some();
            if input.fallback_scope().is_some() {
                deferred.push(input);
            } else {
                input.prepare(source, catalog, update)?;
            }
        }
        let Some(Term::Select {
            items,
            mut sources,
            filter,
            ..
        }) = query.terms.pop()
        else {
            unreachable!()
        };
        super::validate_star_sources(&items, &sources)?;
        // A scalar SELECT without FROM evaluates directly on the target row.
        let remaining = (kind == Kind::Exists || !sources.is_empty()).then_some(remaining);
        let super::Input {
            names,
            columns,
            rows,
        } = if skip_projection
            && sources.len() == 1
            && sources[0].joins.is_empty()
            && filter
                .as_ref()
                .is_none_or(|x| x.constant_filter().is_some())
        {
            source.scan(
                catalog,
                sources.pop().unwrap().first,
                &mut None,
                Destination::exists(),
                vec![],
            )?
        } else {
            source.scan_sources(sources, catalog)?
        };
        let mut projection = vec![];
        let mut aggregate = None;
        for item in items {
            match item {
                Item::Expression(expr, _) => projection.push(expr),
                Item::Aggregate(agg, _) => {
                    aggregate = Some(Box::new(agg));
                }
                Item::Star if names.iter().any(|b| b.visible.is_some()) => (),
                Item::QualifiedStar(table)
                    if names.iter().any(|b| b.table.as_ref() == Some(&table)) =>
                {
                    continue;
                }
                _ => return Err("star requires a source".into()),
            }
        }
        let width = columns.len();
        let mut probe = Probe {
            rows: Arc::default(),
            remaining,
            width,
            filter,
            projection,
            aggregate,
            union: None,
            skip_projection,
            scalar_type: (kind == Kind::Scalar).then_some(Type::Null),
            limit: query
                .limit
                .map(|n| n.count(usize::MAX, source.schema_only))
                .transpose()?
                .unwrap_or(usize::MAX)
                .min(if source.schema_only { 0 } else { outer_limit }),
        };
        // Release a self-contained scan before materializing sibling inputs.
        // A failed local bind is retried with the enclosing scope at bind time.
        let skip_scan = probe.limit == 0;
        if check_fallbacks(&deferred, &names).is_ok() {
            resolve_inputs(update, &mut deferred, source, catalog, &names, &columns)?;
        }
        if deferred.is_empty()
            && let Ok(local) = probe.bound(&names, &columns)
        {
            return local.materialize(if skip_scan { &[] } else { &rows });
        }
        // A discarded scalar may reference the outer row only in its
        // projection. Its independent predicate still runs on the local scan.
        if unused
            && kind == Kind::Scalar
            && !skip_scan
            && let Some(mut filter) = probe.filter.clone()
            && filter.bind(&names, &columns).is_ok()
        {
            for row in rows.iter() {
                filter.matches_filter(row, true)?;
            }
        }
        // Only correlated probes need a snapshot that outlives this scan.
        probe.rows = Arc::new(rows.into_owned());
        Ok(Self::Select {
            names,
            columns,
            probe,
            pending: (!deferred.is_empty()).then(|| {
                Box::new(Pending {
                    update,
                    source: source.clone(),
                    catalog: catalog.clone(),
                    inputs: deferred,
                    error: None,
                })
            }),
        })
    }

    fn scalar(ty: Type, value: Value) -> Result<Self> {
        if ty == Type::Mixed {
            return Err("scalar subquery requires a common type".into());
        }
        Ok(Self::Constant(Expr::Scalar(Arc::new((
            ty,
            coerce(value, ty)?,
        )))))
    }

    pub(crate) fn bind(
        &mut self,
        outer: &[crate::Binding],
        types: &[Type],
        offset: usize,
    ) -> Result<Expr> {
        let (names, columns, probe, pending) = match self {
            Self::Constant(expr) => return Ok(expr.clone()),
            Self::Union(plan) => {
                return Ok(Expr::Probe(Box::new(plan.bind(outer, types, offset)?)));
            }
            Self::Select {
                names,
                columns,
                probe,
                pending,
            } => (names, columns, probe, pending),
        };
        let (scope, columns) = combined_scope(names, columns, outer, types, offset);
        if let Some(pending) = pending {
            let Pending {
                update,
                source,
                catalog,
                inputs,
                error,
            } = pending.as_mut();
            check_fallbacks(inputs, &scope)?;
            if !inputs.is_empty() {
                *error = resolve_inputs(*update, inputs, source, catalog, &scope, &columns).err();
            }
            if let Some(err) = error {
                return Err(err.clone());
            }
        }
        Ok(Expr::Probe(Box::new(probe.bound(&scope, &columns)?)))
    }
}

fn combined_scope(
    names: &[crate::Binding],
    columns: &[Type],
    outer: &[crate::Binding],
    types: &[Type],
    offset: usize,
) -> (Vec<crate::Binding>, Vec<Type>) {
    // Bare names and qualified names shadow independently. Keep every slot
    // in row order even when its name is hidden by a nearer scope.
    let mut scope = names.to_vec();
    // QUALIFY reserves leading slots for unprojected window ranks.
    for mut b in outer.iter().cloned() {
        if names
            .iter()
            .any(|local| local.name == b.name && local.visible.is_some())
        {
            b.visible = None;
        }
        if names
            .iter()
            .any(|local| local.table == b.table && local.name == b.name)
        {
            b.table = None;
        }
        scope.push(b.offset(columns.len() + offset));
    }
    let mut columns = columns.to_vec();
    columns.extend_from_slice(types);
    (scope, columns)
}

impl Probe {
    fn bound(&self, names: &[crate::Binding], columns: &[Type]) -> Result<Self> {
        let mut probe = self.clone();
        for expr in probe.filter.iter_mut().chain(&mut probe.projection) {
            expr.bind_scope(names, &mut [], 0, columns.len(), columns)?;
        }
        if probe.scalar_type.is_some() {
            let ty = if let Some(agg) = &mut probe.aggregate {
                // Only the predicate may correlate. FULL JOIN USING adds
                // coalesced slots without adding names.
                let local = names.partition_point(|b| b.slot < self.width);
                agg.arg.bind_scope(
                    &names[..local],
                    &mut [],
                    0,
                    self.width,
                    &columns[..self.width],
                )?;
                agg.bind_type(agg.arg.ty(columns))?
            } else {
                probe.projection[0].ty(columns)
            };
            if ty == Type::Mixed {
                return Err("scalar subquery requires a common type".into());
            }
            probe.scalar_type = Some(ty);
        }
        Ok(probe)
    }

    fn projected_expressions(&self) -> impl Iterator<Item = &Expr> {
        self.projection
            .iter()
            .chain(self.aggregate.iter().map(|agg| &agg.arg))
    }

    pub(crate) fn is_volatile(&self) -> bool {
        self.filter
            .iter()
            .chain(self.projected_expressions())
            .any(Expr::is_volatile)
    }

    // Check volatility across the whole probe, but reserve streams only
    // for expressions that survive binding and projection pruning.
    pub(crate) fn initialize_random(&self) {
        if self.limit != 0 {
            if let Some(filter) = &self.filter {
                filter.initialize_random();
            }
            if !self.skip_projection {
                self.projected_expressions()
                    .for_each(Expr::initialize_random);
            }
        }
    }

    pub(crate) fn ty(&self) -> Type {
        self.scalar_type.unwrap_or(Type::Bool)
    }

    pub(crate) fn slots_match(&self, check: crate::SlotCheck<'_>) -> bool {
        use crate::SlotUsage;
        let inner = Some(crate::SlotCheck {
            accept: &|i| i < self.width || (check.accept)(i - self.width),
            usage: check.usage,
        });
        // Validate all references, but EXISTS never reads its projection.
        // DuckDB still supplies row-dependent correlations to an empty scan.
        match check.usage {
            SlotUsage::LiteralPredicate if self.union.is_none() && self.rows.is_empty() => {
                return true;
            }
            SlotUsage::Predicate | SlotUsage::LiteralPredicate if self.limit == 0 => return true,
            _ => {}
        }
        if let Some(input) = &self.union
            && !input.slots_match(check)
        {
            return false;
        }
        let projection_required =
            self.scalar_type.is_some() || matches!(check.usage, SlotUsage::Bound);
        (!projection_required || self.projected_expressions().all(|x| x.slots_match(inner)))
            && self.filter.as_ref().is_none_or(|x| x.slots_match(inner))
    }

    fn matches(&self, row: &[Value]) -> Result<bool> {
        match &self.filter {
            Some(filter) => filter.matches_filter(row, true),
            None => Ok(true),
        }
    }

    fn finish(aggregate: &AggregateKind, value: Value) -> Value {
        match aggregate {
            AggregateKind::Reduce(Reduction::Avg { counts, .. }) => {
                super::reduction::finish_average(&value, counts, 0)
            }
            _ => value,
        }
    }

    // Reset the accumulator per outer row, but share the bound argument
    // (which may contain a materialized IN lookup).
    fn reduction(&self) -> Option<(AggregateKind, &Expr)> {
        self.aggregate
            .as_ref()
            .map(|agg| (agg.kind.clone(), &agg.arg))
    }

    fn materialize(&self, rows: &[crate::Row]) -> Result<Prepared> {
        self.initialize_random();
        let mut aggregate = self.reduction();
        let mut count: usize = 0;
        let mut value = Value::Null;
        for row in rows {
            if self.matches(row)? {
                if !self.skip_projection {
                    if let Some((agg, arg)) = &mut aggregate {
                        agg.update(&mut value, arg.eval(row)?, self.ty(), row, 0)?;
                    } else {
                        let projected = self.projection[0].eval(row)?;
                        if count == 0 {
                            value = projected;
                        }
                    }
                }
                count += 1;
            }
        }
        let count = count.min(self.limit);
        if let Some(ty) = self.scalar_type {
            if let Some((agg, _)) = aggregate {
                let value = if self.skip_projection || self.limit == 0 {
                    Value::Null
                } else {
                    Self::finish(&agg, value)
                };
                return Prepared::scalar(ty, value);
            }
            if !self.skip_projection && count > 1 {
                return Err(TOO_MANY.into());
            }
            Prepared::scalar(ty, if count == 0 { Value::Null } else { value })
        } else {
            Ok(Prepared::Constant(Expr::Literal(Value::Bool(count != 0))))
        }
    }

    pub(crate) fn eval(&self, outer: &[Value]) -> Result<Value> {
        let empty = if self.scalar_type.is_some() {
            Value::Null
        } else {
            Value::Bool(false)
        };
        if self.limit == 0 {
            return Ok(empty);
        }
        if let (Some(union), Some(agg)) = (&self.union, &self.aggregate) {
            return union.reduce(outer, agg.kind.clone(), &agg.arg, self.ty());
        }
        let mut aggregate = self.reduction();
        let mut result = None;
        let mut joined = Vec::new();
        for inner in self.rows.iter() {
            // Bound actual comparisons across outer rows and clones of this probe.
            if let Some(remaining) = &self.remaining {
                remaining
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                    .map_err(|_| "cross product limit")?;
            }
            let row = if self.width == 0 {
                outer
            } else {
                joined.clear();
                joined.extend_from_slice(inner);
                joined.extend_from_slice(outer);
                &joined
            };
            if !self.matches(row)? {
                continue;
            }
            if self.scalar_type.is_none() {
                return Ok(Value::Bool(true));
            }
            if let Some((agg, arg)) = &mut aggregate {
                agg.update(
                    result.get_or_insert(Value::Null),
                    arg.eval(row)?,
                    self.ty(),
                    row,
                    0,
                )?;
                // LIMIT applies to the aggregate row, not its inputs.
                continue;
            }
            if result.is_some() {
                return Err(TOO_MANY.into());
            }
            result = Some(self.projection[0].eval(row)?);
            if self.limit == 1 {
                break;
            }
        }
        if let Some((agg, _)) = aggregate {
            result = Some(Self::finish(&agg, result.unwrap_or(Value::Null)));
        }
        match (result, self.scalar_type) {
            (Some(value), Some(ty)) => coerce(value, ty),
            _ => Ok(empty),
        }
    }
}

#[test]
fn uncorrelated_exists_releases_scan_before_outer_binding() {
    use super::{FromItem, Item, Relation, Source, Term};
    let query = Query {
        terms: vec![Term::Select {
            items: vec![Item::Expression(Expr::Column(None, "i".into()), None)],
            sources: vec![FromItem {
                first: Source {
                    relation: Relation::Range(
                        super::RangeKind::Range,
                        vec![Expr::Literal(Value::Int(2))],
                        None,
                    ),
                    alias: Some("t".into()),
                    columns: vec!["i".into()],
                },
                joins: vec![],
            }],
            filter: None,
            group: None,
            distinct: false,
            qualify: None,
        }],
        ..Query::default()
    };
    assert!(matches!(
        Prepared::new(
            &Catalog::default(),
            &Catalog::default(),
            query,
            Kind::Exists,
            false,
            false,
            Arc::default()
        ),
        Ok(Prepared::Constant(Expr::Literal(Value::Bool(true))))
    ));
}

mod select;
use super::{
    Catalog, Destination, Expr, GroupKey, HashSet, Parser, Query, Result, Token, Type, Value,
};
use select::{ColumnData, Select};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// Recursive members reuse the parsed expressions but refresh their inputs each iteration.
type Column = Arc<Mutex<Option<Arc<ColumnData>>>>;

pub(crate) type Scalar = Arc<Mutex<Option<(Type, Value)>>>;

#[derive(Clone)]
enum Target {
    Membership(Column),
    Scalar(Scalar),
    Exists(Exists, Arc<AtomicUsize>),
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
            Expr::Scalar(cell) => {
                let nested = self
                    .inputs
                    .iter()
                    .find(|i| matches!(&i.target, Target::Scalar(c) if Arc::ptr_eq(c, cell)))?;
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
            Expr::Scalar(cell) => scope.inputs.iter().any(|input| {
                matches!(&input.target, Target::Scalar(c) if Arc::ptr_eq(c, cell))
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
        matches!(self.target, Target::Scalar(_))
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
            Expr::Scalar(cell) => inputs
                .iter()
                .find(|i| matches!(&i.target, Target::Scalar(c) if Arc::ptr_eq(c, cell)))?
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
            Expr::Scalar(_) if inputs.len() == 1 => inputs[0].inline_projection(),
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
        if let Target::Exists(cell, remaining) = self.target {
            let prepared = Prepared::new(scope, catalog, self.query, remaining)?;
            *cell.lock().unwrap() = Some(prepared);
            return Ok(());
        }
        if let Target::Membership(column) = self.target {
            let data = ColumnData::new(scope, catalog, self.query, self.unused)?;
            *column.lock().unwrap() = Some(Arc::new(data));
            return Ok(());
        }
        let Target::Scalar(cell) = self.target else {
            unreachable!()
        };
        let table = if self.unused {
            scope.scoped_query(self.query, catalog, Destination::exists(), None)?
        } else {
            scope.scoped_query(self.query, catalog, Destination::Read, None)?
        };
        let [ty] = table.types.as_slice() else {
            return Err("scalar subquery must return one column".into());
        };
        if !self.unused && table.data.rows.len() > 1 {
            return Err("More than one row returned by a subquery used as an expression".into());
        }
        if *ty == Type::Mixed {
            return Err("scalar subquery requires a common type".into());
        }
        let value = table
            .data
            .rows
            .into_iter()
            .flatten()
            .next()
            .unwrap_or(Value::Null);
        let ty = *ty;
        *cell.lock().unwrap() = Some((ty, coerce(value, ty)?));
        Ok(())
    }
}

#[derive(Clone)]
enum Candidates {
    Expressions(Vec<Expr>),
    List(Vec<Expr>, Type),
    Query(Column),
    Correlated(Box<Select>),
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
        if exists {
            let cell = Exists::default();
            self.inputs.push(Input {
                query,
                target: Target::Exists(
                    cell.clone(),
                    Arc::new(AtomicUsize::new(super::MAX_PRODUCT_ROWS)),
                ),
                fallback: None,
                projected: None,
                unused: false,
            });
            return Ok(Expr::Exists(cell));
        }
        let cell = Scalar::default();
        let target = Target::Scalar(cell.clone());
        self.inputs.push(Input {
            query,
            target,
            projected: None,
            unused: false,
            fallback: None,
        });
        Ok(Expr::Scalar(cell))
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

    pub(crate) fn correlated_slots_match(&self, allowed: Option<crate::SlotCheck<'_>>) -> bool {
        match &self.candidates {
            Candidates::Correlated(select) => {
                allowed.is_some_and(|check| select.slots_match(check))
            }
            _ => true,
        }
    }

    pub(crate) fn all_nodes(&self, check: &impl Fn(&Expr) -> bool) -> bool {
        self.probe.all_nodes(check)
            && match &self.candidates {
                Candidates::Query(_) | Candidates::Bound(_) => true,
                Candidates::Correlated(_) => true,
                Candidates::Expressions(xs) | Candidates::List(xs, _) => {
                    xs.iter().all(|x| x.all_nodes(check))
                }
            }
    }

    pub(crate) fn bind(
        &mut self,
        names: &[crate::Binding],
        offset: usize,
        mut bind: impl FnMut(&mut Expr) -> Result<()>,
        columns: &[Type],
    ) -> Result<()> {
        bind(&mut self.probe)?;
        let mut ty = self.probe.ty(columns);
        match &mut self.candidates {
            Candidates::Query(column) => {
                let input_type = |other| {
                    if ty != Type::Null
                        && other != Type::Null
                        && (ty == Type::Text) != (other == Type::Text)
                        && !matches!(self.probe, Expr::Literal(Value::Text(_)))
                    {
                        return Err("IN subquery requires an explicit cast".into());
                    }
                    comparison_type(ty, other)
                };
                // A local EXISTS bind may retry with outer names after binding this IN.
                let data = column
                    .lock()
                    .unwrap()
                    .clone()
                    .ok_or("unresolved IN query")?;
                self.candidates = match data.as_ref() {
                    ColumnData::Values(other, values) => {
                        ty = input_type(*other)?;
                        let mut keys = HashSet::new();
                        for value in values {
                            keys.insert(GroupKey::new(&coerce(value.clone(), ty)?));
                        }
                        Candidates::Bound(keys)
                    }
                    ColumnData::Deferred(select) => {
                        let mut select = select.clone();
                        let outer = names
                            .iter()
                            .cloned()
                            .map(|b| b.offset(offset))
                            .collect::<Vec<_>>();
                        let schema = select.bind(&outer, columns)?;
                        ty = input_type(select::single(&schema.columns)?)?;
                        Candidates::Correlated(select)
                    }
                };
            }
            Candidates::Correlated(_) | Candidates::Bound(_) => {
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
            Candidates::Correlated(select) => {
                let mut matched = false;
                let mut unknown = false;
                let key = GroupKey::new(&probe);
                for value in select.eval(row)?.rows.into_owned().into_iter().flatten() {
                    let value = coerce(value, self.ty)?;
                    if value == Value::Null || probe == Value::Null {
                        unknown = true;
                    } else {
                        matched |= key == GroupKey::new(&value);
                    }
                }
                (matched, unknown)
            }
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

pub(crate) type Exists = Arc<Mutex<Option<Prepared>>>;

// A COALESCE fallback can depend on a column in an enclosing probe.
// Keep its inputs intact until all their widths can be resolved together.
#[derive(Clone)]
pub(crate) struct Pending {
    source: Catalog,
    catalog: Catalog,
    inputs: Vec<Input>,
    error: Option<String>,
}

impl Pending {
    fn resolve(&mut self, names: &[crate::Binding], types: &[Type]) -> Result<()> {
        let Pending {
            source,
            catalog,
            inputs,
            error,
        } = self;
        check_fallbacks(inputs, names)?;
        if !inputs.is_empty() {
            *error = resolve_inputs(inputs, source, catalog, names, types).err();
        }
        if let Some(err) = error {
            return Err(err.clone());
        }
        Ok(())
    }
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
    inputs: &mut Vec<Input>,
    source: &Catalog,
    catalog: &Catalog,
    names: &[crate::Binding],
    types: &[Type],
) -> Result<()> {
    for mut input in inputs.drain(..) {
        input.resolve_fallback(names, types)?;
        input.materialize(source, catalog)?;
    }
    Ok(())
}

pub(crate) enum Prepared {
    Constant(bool),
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
    remaining: Arc<AtomicUsize>,
    width: usize,
    filter: Option<Expr>,
    projection: Vec<Expr>,
    limit_zero: bool,
}

impl Prepared {
    fn new(
        source: &Catalog,
        catalog: &Catalog,
        mut query: Query,
        remaining: Arc<AtomicUsize>,
    ) -> Result<Self> {
        use super::{Item, Term};
        if !source.schema_only && query.guaranteed_empty() {
            let mut empty = source.clone();
            empty.schema_only = true;
            return Self::new(&empty, catalog, query, remaining);
        }
        if !query.ctes.is_empty() {
            let scope = source.with_scope(&mut query, catalog)?;
            return Self::new(&scope, catalog, query, remaining);
        }
        if query.inputs.is_empty()
            && query.order.is_empty()
            && query.limit.is_none()
            && query.offset.is_none()
            && let [Term::Grouped(inner)] = query.terms.as_mut_slice()
        {
            return Self::new(source, catalog, std::mem::take(inner.as_mut()), remaining);
        }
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
            ] => items.iter().all(|item| {
                matches!(
                    item,
                    Item::Expression(..) | Item::Star | Item::QualifiedStar(_)
                )
            }),
            _ => false,
        };
        if !plain_select || !query.order.is_empty() || query.offset.is_some() {
            let table = source.scoped_query(query, catalog, Destination::exists(), None)?;
            return Ok(Self::Constant(!table.data.rows.is_empty()));
        }
        let mut deferred = vec![];
        for mut input in query.inputs.into_vec() {
            input.unused |= input.projected.is_some();
            if input.fallback_scope().is_some() {
                deferred.push(input);
            } else {
                input.materialize(source, catalog)?;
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
        let super::Input {
            names,
            columns,
            rows,
        } = if sources.len() == 1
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
        for item in items {
            match item {
                Item::Expression(expr, _) => projection.push(expr),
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
            limit_zero: query
                .limit
                .map(|n| n.count(usize::MAX, source.schema_only))
                .transpose()?
                == Some(0)
                || source.schema_only,
        };
        // Release a self-contained scan before materializing sibling inputs.
        // A failed local bind is retried with the enclosing scope at bind time.
        if check_fallbacks(&deferred, &names).is_ok() {
            resolve_inputs(&mut deferred, source, catalog, &names, &columns)?;
        }
        if deferred.is_empty()
            && let Ok(local) = probe.bound(&names, &columns)
        {
            return Ok(Self::Constant(
                !local.limit_zero && local.materialize(&rows)?,
            ));
        }
        // Only correlated probes need a snapshot that outlives this scan.
        probe.rows = Arc::new(rows.into_owned());
        Ok(Self::Select {
            names,
            columns,
            probe,
            pending: (!deferred.is_empty()).then(|| {
                Box::new(Pending {
                    source: source.clone(),
                    catalog: catalog.clone(),
                    inputs: deferred,
                    error: None,
                })
            }),
        })
    }

    pub(crate) fn bind(
        &mut self,
        outer: &[crate::Binding],
        types: &[Type],
        offset: usize,
    ) -> Result<Expr> {
        let (names, columns, probe, pending) = match self {
            Self::Constant(found) => return Ok(Expr::Literal(Value::Bool(*found))),
            Self::Select {
                names,
                columns,
                probe,
                pending,
            } => (names, columns, probe, pending),
        };
        let mut scope = names.clone();
        extend_scope(&mut scope, outer, columns.len() + offset);
        let mut columns = columns.clone();
        columns.extend_from_slice(types);
        if let Some(pending) = pending {
            pending.resolve(&scope, &columns)?;
        }
        Ok(Expr::Probe(Box::new(probe.bound(&scope, &columns)?)))
    }
}

impl Probe {
    fn bound(&self, names: &[crate::Binding], columns: &[Type]) -> Result<Self> {
        let mut probe = self.clone();
        for expr in probe.filter.iter_mut().chain(&mut probe.projection) {
            expr.bind_scope(names, &mut [], 0, columns.len(), columns)?;
        }
        Ok(probe)
    }

    pub(crate) fn is_volatile(&self) -> bool {
        self.filter
            .iter()
            .chain(&self.projection)
            .any(Expr::is_volatile)
    }

    // Validate volatility across the whole probe, but reserve streams only
    // for predicates that survive binding and projection pruning.
    pub(crate) fn initialize_random(&self) {
        if !self.limit_zero
            && let Some(filter) = &self.filter
        {
            filter.initialize_random();
        }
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
            SlotUsage::Bound if !self.projection.iter().all(|x| x.slots_match(inner)) => {
                return false;
            }
            SlotUsage::LiteralPredicate if self.rows.is_empty() => return true,
            SlotUsage::Predicate | SlotUsage::LiteralPredicate if self.limit_zero => return true,
            _ => {}
        }
        self.filter.as_ref().is_none_or(|x| x.slots_match(inner))
    }

    fn matches(&self, row: &[Value]) -> Result<bool> {
        match &self.filter {
            Some(filter) => filter.matches_filter(row, true),
            None => Ok(true),
        }
    }

    fn materialize(&self, rows: &[crate::Row]) -> Result<bool> {
        self.initialize_random();
        let mut found = false;
        for row in rows {
            found |= self.matches(row)?;
        }
        Ok(found)
    }

    pub(crate) fn eval(&self, outer: &[Value]) -> Result<Value> {
        if self.limit_zero {
            return Ok(Value::Bool(false));
        }
        let mut row = Vec::with_capacity(self.width + outer.len());
        for inner in self.rows.iter() {
            // Bound actual comparisons across outer rows and clones of this probe.
            self.remaining
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .map_err(|_| "cross product limit")?;
            row.clear();
            row.extend_from_slice(inner);
            row.extend_from_slice(outer);
            if self.matches(&row)? {
                return Ok(Value::Bool(true));
            }
        }
        Ok(Value::Bool(false))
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
            Arc::default()
        ),
        Ok(Prepared::Constant(true))
    ));
}

fn extend_scope(scope: &mut Vec<crate::Binding>, outer: &[crate::Binding], width: usize) {
    // Bare names and qualified names shadow independently. Keep every slot
    // in row order even when its name is hidden by a nearer scope.
    let local_count = scope.len();
    // QUALIFY reserves leading slots for unprojected window ranks.
    for mut b in outer.iter().cloned() {
        if scope[..local_count]
            .iter()
            .any(|local| local.name == b.name && local.visible.is_some())
        {
            b.visible = None;
        }
        if scope[..local_count]
            .iter()
            .any(|local| local.table == b.table && local.name == b.name)
        {
            b.table = None;
        }
        scope.push(b.offset(width));
    }
}

fn ungroup(mut query: Query) -> Query {
    use super::Term;
    while query.ctes.is_empty()
        && query.inputs.is_empty()
        && query.order.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && let [Term::Grouped(inner)] = query.terms.as_mut_slice()
    {
        query = std::mem::take(inner.as_mut());
    }
    query
}

use super::{
    Catalog, Destination, Expr, GroupKey, HashSet, Parser, Query, Result, Token, Type, Value,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

// Recursive members reuse the parsed expressions but refresh their inputs each iteration.
type QueryResult = Arc<Mutex<Option<super::Table>>>;

pub(crate) type Scalar = Arc<Mutex<Option<(Type, Value)>>>;

#[derive(Clone)]
enum Target {
    Membership(QueryResult),
    Scalar(Scalar),
    Exists(Scalar),
}

// Each enclosing query runs its uncorrelated inputs once, against its own snapshot.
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
        let table = if self.unused || matches!(self.target, Target::Exists(_)) {
            scope.scoped_query(self.query, catalog, Destination::exists(), None)?
        } else {
            scope.scoped_query(self.query, catalog, Destination::Read, None)?
        };
        match self.target {
            Target::Exists(cell) => {
                *cell.lock().unwrap() =
                    Some((Type::Bool, Value::Bool(!table.data.rows.is_empty())));
            }
            Target::Scalar(cell) => {
                let [ty] = table.types.as_slice() else {
                    return Err("scalar subquery must return one column".into());
                };
                if !self.unused && table.data.rows.len() > 1 {
                    return Err(
                        "More than one row returned by a subquery used as an expression".into(),
                    );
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
            }
            Target::Membership(result) => *result.lock().unwrap() = Some(table),
        }
        Ok(())
    }
}

#[derive(Clone)]
enum Candidates {
    Expressions(Vec<Expr>),
    List(Vec<Expr>, Type),
    Query(QueryResult),
    Bound(HashSet<GroupKey>),
    Rows(RowKeys),
}

#[derive(Clone)]
struct RowKeys {
    types: Vec<Type>,
    complete: RowIndex,
    partial: HashMap<Vec<usize>, RowIndex>,
}

// Each index contains only the non-NULL columns shared by one RHS pattern.
#[derive(Clone, Default)]
struct RowIndex {
    keys: HashSet<Vec<GroupKey>>,
    postings: OnceLock<Vec<HashMap<GroupKey, Vec<usize>>>>,
}

fn present(key: &[GroupKey]) -> Vec<usize> {
    key.iter()
        .enumerate()
        .filter_map(|(i, v)| (*v != GroupKey::Null).then_some(i))
        .collect()
}

fn project(key: &[GroupKey], columns: &[usize]) -> Vec<GroupKey> {
    columns.iter().map(|&i| key[i].clone()).collect()
}

impl RowIndex {
    fn compatible(&self, probe: &[GroupKey]) -> bool {
        if self.keys.is_empty() {
            return false;
        }
        if !probe.contains(&GroupKey::Null) {
            return self.keys.contains(probe);
        }
        if probe.iter().all(|v| *v == GroupKey::Null) {
            return true;
        }
        // Only nullable probes need subset lookups. Index each field once
        // rather than materializing every possible subset of a wide key.
        let postings = self.postings.get_or_init(|| {
            let mut columns = vec![HashMap::<_, Vec<usize>>::new(); probe.len()];
            for (id, key) in self.keys.iter().enumerate() {
                for (column, value) in columns.iter_mut().zip(key) {
                    column.entry(value.clone()).or_default().push(id);
                }
            }
            columns
        });
        let mut matches = Vec::new();
        for (value, column) in probe.iter().zip(postings) {
            if *value != GroupKey::Null {
                let Some(ids) = column.get(value) else {
                    return false;
                };
                matches.push(ids);
            }
        }
        // IDs are appended in order. Intersect starting with the rarest value.
        matches.sort_unstable_by_key(|ids| ids.len());
        matches[0]
            .iter()
            .any(|id| matches[1..].iter().all(|ids| ids.binary_search(id).is_ok()))
    }
}

#[derive(Clone)]
pub(crate) struct Predicate {
    probe: Vec<Expr>,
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
        let values =
            self.at_keyword(first, "values") && tokens.get(first + 1) == Some(&Token::LParen);
        if !self.at_keyword(first, "select")
            && !self.at_keyword(first, "from")
            && !self.at_keyword(first, "with")
            && !values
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
                && ![
                    "union",
                    "except",
                    "intersect",
                    "order",
                    "limit",
                    "offset",
                    "fetch",
                ]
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
        let cell = Scalar::default();
        let target = if exists {
            Target::Exists(cell.clone())
        } else {
            Target::Scalar(cell.clone())
        };
        self.inputs.push(Input {
            query,
            target,
            projected: None,
            unused: false,
            fallback: None,
        });
        Ok(Expr::Scalar(cell))
    }

    pub(crate) fn row_membership(&mut self, first: Expr, min: u8, depth: u8) -> Result<Expr> {
        let mut fields = vec![first];
        while self.eat(Token::Comma) && self.peek() != &Token::RParen {
            fields.push(self.expr(0, depth + 1)?);
        }
        self.expect(Token::RParen)?;
        if min > 4 {
            return Err("unexpected row probe".into());
        }
        self.in_predicate(fields, depth, true)
    }

    pub(crate) fn membership(&mut self, probe: Expr, depth: u8) -> Result<Expr> {
        self.in_predicate(vec![probe], depth, false)
    }

    fn in_predicate(&mut self, probe: Vec<Expr>, depth: u8, require_query: bool) -> Result<Expr> {
        let negated = self.keyword("not");
        self.require("in")?;
        let list = self.eat(Token::LBracket);
        if !list {
            self.expect(Token::LParen)?;
        }
        let candidates = if !list && self.starts_query(0) {
            let query = self.nested_input(depth)?;
            let result = QueryResult::default();
            self.inputs.push(Input {
                query,
                target: Target::Membership(result.clone()),
                projected: None,
                unused: false,
                fallback: None,
            });
            Candidates::Query(result)
        } else if require_query {
            return Err("row IN requires a subquery".into());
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

fn query_type(field: &Expr, columns: &[Type], other: Type) -> Result<Type> {
    let ty = field.ty(columns);
    if ty != Type::Null
        && other != Type::Null
        && (ty == Type::Text) != (other == Type::Text)
        && !matches!(field, Expr::Literal(Value::Text(_)))
    {
        return Err("IN subquery requires an explicit cast".into());
    }
    comparison_type(ty, other)
}

impl RowKeys {
    fn bind(probe: &[Expr], columns: &[Type], table: &super::Table) -> Result<Self> {
        let types = probe
            .iter()
            .zip(&table.types)
            .map(|(field, &other)| query_type(field, columns, other))
            .collect::<Result<Vec<_>>>()?;
        let mut complete = RowIndex::default();
        let mut partial = HashMap::<_, RowIndex>::new();
        for row in &table.data.rows {
            let mut key = row
                .iter()
                .zip(&types)
                .map(|(v, &ty)| Ok(GroupKey::new(&coerce(v.clone(), ty)?)))
                .collect::<Result<Vec<_>>>()?;
            if key.contains(&GroupKey::Null) {
                let columns = present(&key);
                key.retain(|v| *v != GroupKey::Null);
                partial.entry(columns).or_default().keys.insert(key);
            } else {
                complete.keys.insert(key);
            }
        }
        Ok(Self {
            types,
            complete,
            partial,
        })
    }

    fn eval(&self, fields: &[Expr], row: &[Value], negated: bool) -> Result<Value> {
        let probe = fields
            .iter()
            .zip(&self.types)
            .map(|(field, &ty)| Ok(GroupKey::new(&coerce(field.eval(row)?, ty)?)))
            .collect::<Result<Vec<_>>>()?;
        if self.complete.compatible(&probe) {
            return Ok(if probe.contains(&GroupKey::Null) {
                Value::Null
            } else {
                Value::Bool(!negated)
            });
        }
        if self
            .partial
            .iter()
            .any(|(columns, index)| index.compatible(&project(&probe, columns)))
        {
            Ok(Value::Null)
        } else {
            Ok(Value::Bool(negated))
        }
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
            self.probe[0].default_sql()?
        ))
    }

    pub(crate) fn all_nodes(&self, check: &impl Fn(&Expr) -> bool) -> bool {
        self.probe.iter().all(|field| field.all_nodes(check))
            && match &self.candidates {
                Candidates::Query(_) | Candidates::Bound(_) | Candidates::Rows(_) => true,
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
        for field in &mut self.probe {
            bind(field)?;
        }
        let mut ty = self.probe[0].ty(columns);
        match &mut self.candidates {
            Candidates::Query(result) => {
                let table = result.lock().unwrap().take().ok_or("unresolved IN query")?;
                if table.types.len() != self.probe.len() {
                    return Err("IN subquery column count mismatch".into());
                }
                if self.probe.len() > 1 {
                    self.candidates =
                        Candidates::Rows(RowKeys::bind(&self.probe, columns, &table)?);
                    return Ok(());
                }
                ty = query_type(&self.probe[0], columns, table.types[0])?;
                let mut keys = HashSet::new();
                for value in table.data.rows.into_iter().flatten() {
                    keys.insert(GroupKey::new(&coerce(value, ty)?));
                }
                self.candidates = Candidates::Bound(keys);
            }
            Candidates::Bound(_) | Candidates::Rows(_) => {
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
        let scalar = || coerce(self.probe[0].eval(row)?, self.ty);
        let (matched, unknown) = match &self.candidates {
            Candidates::Query(_) => return Err("unbound IN query".into()),
            Candidates::Rows(keys) => return keys.eval(&self.probe, row, self.negated),
            Candidates::Bound(keys) => {
                let probe = scalar()?;
                (
                    probe != Value::Null && keys.contains(&GroupKey::new(&probe)),
                    !keys.is_empty() && (probe == Value::Null || keys.contains(&GroupKey::Null)),
                )
            }
            Candidates::Expressions(xs) | Candidates::List(xs, _) => {
                let probe = scalar()?;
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
                        if (filter || matches!(self.probe[0], Expr::Literal(_)))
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

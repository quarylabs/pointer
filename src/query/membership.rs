mod select;
use super::{
    Catalog, Destination, Expr, GroupKey, HashSet, Parser, Query, Result, Token, Type, Value,
};
use select::{ColumnData, Select};
use std::sync::{Arc, OnceLock};

type Column = Arc<OnceLock<ColumnData>>;

pub(crate) type Scalar = Arc<OnceLock<(Type, Value)>>;

enum Target {
    Membership(Column),
    Scalar(Scalar),
    Exists(Exists),
}

// Materialize sources once against the enclosing statement snapshot.
pub(crate) struct Input {
    query: Query,
    target: Target,
    pub(super) projected: bool,
    pub(crate) unused: bool,
}

impl Input {
    pub(crate) fn materialize(self, catalog: &Catalog) -> Result<()> {
        match self.target {
            Target::Exists(cell) => cell
                .set(Prepared::new(catalog, self.query)?)
                .map_err(|_| "repeated EXISTS input".into()),
            Target::Scalar(cell) => {
                let table = if self.unused {
                    catalog.query_for_destination(self.query, Destination::Exists, None)?
                } else {
                    catalog.query(self.query)?
                };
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
                cell.set((ty, coerce(value, ty)?))
                    .map_err(|_| "repeated scalar input".into())
            }
            Target::Membership(column) => column
                .set(ColumnData::new(catalog, self.query, self.unused)?)
                .map_err(|_| "repeated IN input".into()),
        }
    }
}

#[derive(Clone)]
enum Candidates {
    Expressions(Vec<Expr>),
    List(Vec<Expr>, Type),
    Correlated(Box<Select>, Token),
    Query(Column, Token),
    Bound {
        keys: HashSet<GroupKey>,
        unequal: bool,
    },
    Extreme {
        op: Token,
        value: Option<Value>,
        has_null: bool,
    },
}

impl Candidates {
    fn from_column(op: &Token, values: &[Value], ty: Type) -> Result<Self> {
        let values = values.iter().map(|v| coerce(v.clone(), ty));
        if matches!(op, Token::Eq | Token::Neq) {
            let mut keys = HashSet::new();
            for value in values {
                keys.insert(GroupKey::new(&value?));
            }
            return Ok(Self::Bound {
                keys,
                unequal: *op == Token::Neq,
            });
        }

        // < ANY and <= ANY need only the maximum; > and >= need the minimum.
        let better = if matches!(op, Token::Lt | Token::LtEq) {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Less
        };
        let mut extreme = None;
        let mut has_null = false;
        for value in values {
            let value = value?;
            if value == Value::Null {
                has_null = true;
                continue;
            }
            if let Some(current) = &extreme
                && value.compare(current)? != better
            {
                continue;
            }
            extreme = Some(value);
        }
        Ok(Self::Extreme {
            op: op.clone(),
            value: extreme,
            has_null,
        })
    }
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
        if !["select", "from", "values"]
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

    pub(super) fn nested_input(&mut self, depth: u8) -> Result<Query> {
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
                target: Target::Exists(cell.clone()),
                projected: false,
                unused: false,
            });
            return Ok(Expr::Exists(cell));
        }
        Ok(self.scalar_query(query))
    }

    pub(super) fn scalar_query(&mut self, query: Query) -> Expr {
        let cell = Scalar::default();
        let target = Target::Scalar(cell.clone());
        self.inputs.push(Input {
            query,
            target,
            projected: false,
            unused: false,
        });
        Expr::Scalar(cell)
    }

    fn comparison_input(&mut self, depth: u8, op: Token) -> Result<Candidates> {
        let query = self.nested_input(depth)?;
        let column = Column::default();
        self.inputs.push(Input {
            query,
            target: Target::Membership(column.clone()),
            projected: false,
            unused: false,
        });
        Ok(Candidates::Query(column, op))
    }

    pub(crate) fn quantified(&mut self, probe: Expr, op: Token, depth: u8) -> Result<Expr> {
        let all = self.keyword("all");
        if !all {
            self.require("any")?;
        }
        self.expect(Token::LParen)?;
        if !self.starts_query(0) {
            return Err("expected ANY/ALL subquery".into());
        }
        // x op ALL(q) is NOT (x inverse_op ANY(q)), including NULL and empty q.
        let op = if all {
            match op {
                Token::Eq => Token::Neq,
                Token::Neq => Token::Eq,
                Token::Lt => Token::GtEq,
                Token::LtEq => Token::Gt,
                Token::Gt => Token::LtEq,
                Token::GtEq => Token::Lt,
                _ => unreachable!(),
            }
        } else {
            op
        };
        Ok(Expr::In(Box::new(Predicate {
            probe,
            candidates: self.comparison_input(depth, op)?,
            negated: all,
            ty: Type::Null,
        })))
    }

    pub(crate) fn membership(&mut self, probe: Expr, depth: u8) -> Result<Expr> {
        let negated = self.keyword("not");
        self.require("in")?;
        let list = self.eat(Token::LBracket);
        if !list {
            self.expect(Token::LParen)?;
        }
        let candidates = if !list && self.starts_query(0) {
            self.comparison_input(depth, Token::Eq)?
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

    pub(crate) fn slots_match(&self, allowed: &dyn Fn(usize) -> bool) -> bool {
        self.probe.slots_match(allowed)
            && match &self.candidates {
                Candidates::Correlated(select, _) => select.slots_match(allowed),
                Candidates::Query(..) | Candidates::Bound { .. } | Candidates::Extreme { .. } => {
                    true
                }
                Candidates::Expressions(xs) | Candidates::List(xs, _) => {
                    xs.iter().all(|x| x.slots_match(allowed))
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
            Candidates::Query(column, op) => {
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
                self.candidates = match column.get().ok_or("unresolved IN query")? {
                    ColumnData::Values(other, values) => {
                        ty = input_type(*other)?;
                        Candidates::from_column(op, values, ty)?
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
                        Candidates::Correlated(select, op.clone())
                    }
                };
            }
            Candidates::Correlated(..) | Candidates::Bound { .. } | Candidates::Extreme { .. } => {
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
            Candidates::Correlated(select, op) => {
                let mut matched = false;
                let mut unknown = false;
                let key = matches!(op, Token::Eq | Token::Neq).then(|| GroupKey::new(&probe));
                for value in select.eval(row)?.rows.into_owned().into_iter().flatten() {
                    let value = coerce(value, self.ty)?;
                    if value == Value::Null || probe == Value::Null {
                        unknown = true;
                    } else if let Some(key) = &key {
                        matched |= (*key == GroupKey::new(&value)) == (*op == Token::Eq);
                    } else {
                        matched |= probe.clone().binary(op, value)? == Value::Bool(true);
                    }
                }
                (matched, unknown)
            }
            Candidates::Query(..) => return Err("unbound IN query".into()),
            Candidates::Bound { keys, unequal } => {
                let has_null = keys.contains(&GroupKey::Null);
                let found = keys.contains(&GroupKey::new(&probe));
                // <> ANY needs a distinct non-NULL key other than the probe.
                let matched = if *unequal {
                    keys.len() > usize::from(has_null) + usize::from(found)
                } else {
                    found
                };
                (
                    probe != Value::Null && matched,
                    has_null || (probe == Value::Null && !keys.is_empty()),
                )
            }
            Candidates::Extreme {
                op,
                value,
                has_null,
            } => {
                let unknown = *has_null || (probe == Value::Null && value.is_some());
                let matched = match value {
                    Some(value) => probe.binary(op, value.clone())? == Value::Bool(true),
                    None => false,
                };
                (matched, unknown)
            }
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

pub(crate) type Exists = Arc<OnceLock<Prepared>>;

pub(crate) enum Prepared {
    Constant(bool),
    Select {
        names: Vec<crate::Binding>,
        columns: Vec<Type>,
        probe: Probe,
    },
}

#[derive(Clone)]
pub(crate) struct Probe {
    rows: Arc<Vec<crate::Row>>,
    width: usize,
    filter: Option<Expr>,
    projection: Vec<Expr>,
    limit_zero: bool,
}

impl Prepared {
    fn new(catalog: &Catalog, mut query: Query) -> Result<Self> {
        use super::{Item, Term};
        query = ungroup(query);
        if !Select::supported(&query) {
            let table = catalog.query_for_destination(query, Destination::Exists, None)?;
            return Ok(Self::Constant(!table.data.rows.is_empty()));
        }
        for mut input in query.inputs {
            input.unused |= input.projected;
            input.materialize(catalog)?;
        }
        let Some(Term::Select {
            items,
            sources,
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
        } = catalog.scan_sources(sources)?;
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
            width,
            filter,
            projection,
            limit_zero: query
                .limit
                .map(|n| n.count(usize::MAX, catalog.schema_only))
                .transpose()?
                == Some(0),
        };
        // Release a self-contained scan before materializing sibling inputs.
        // A failed local bind is retried with the enclosing scope at bind time.
        if let Ok(local) = probe.bound(&names, &columns) {
            return Ok(Self::Constant(
                !catalog.schema_only && local.materialize(&rows)?,
            ));
        }
        // Only correlated probes need a snapshot that outlives this scan.
        probe.rows = Arc::new(rows.into_owned());
        Ok(Self::Select {
            names,
            columns,
            probe,
        })
    }

    pub(crate) fn bind(
        &self,
        outer: &[crate::Binding],
        types: &[Type],
        offset: usize,
    ) -> Result<Expr> {
        let (names, columns, probe) = match self {
            Self::Constant(found) => return Ok(Expr::Literal(Value::Bool(*found))),
            Self::Select {
                names,
                columns,
                probe,
            } => (names, columns, probe),
        };
        let mut scope = names.clone();
        extend_scope(&mut scope, outer, columns.len() + offset);
        let mut columns = columns.clone();
        columns.extend_from_slice(types);
        Ok(Expr::Probe(Box::new(probe.bound(&scope, &columns)?)))
    }
}

impl Probe {
    fn bound(&self, names: &[crate::Binding], columns: &[Type]) -> Result<Self> {
        let mut probe = self.clone();
        for expr in probe.filter.iter_mut().chain(&mut probe.projection) {
            expr.bind(names, columns)?;
        }
        Ok(probe)
    }

    pub(crate) fn slots_match(&self, allowed: &dyn Fn(usize) -> bool) -> bool {
        self.filter
            .iter()
            .chain(&self.projection)
            .all(|x| x.slots_match(&|i| i < self.width || allowed(i - self.width)))
    }

    fn matches(&self, row: &[Value]) -> Result<bool> {
        match &self.filter {
            Some(filter) => filter.matches_filter(row, true),
            None => Ok(true),
        }
    }

    fn materialize(&self, rows: &[crate::Row]) -> Result<bool> {
        let mut found = false;
        for row in rows {
            found |= self.matches(row)?;
        }
        Ok(found && !self.limit_zero)
    }

    pub(crate) fn eval(&self, outer: &[Value]) -> Result<Value> {
        if self.limit_zero {
            return Ok(Value::Bool(false));
        }
        let mut row = Vec::with_capacity(self.width + outer.len());
        for inner in self.rows.iter() {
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
        Prepared::new(&Catalog::default(), query),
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

pub(super) fn ungroup(mut query: Query) -> Query {
    use super::Term;
    while query.inputs.is_empty()
        && query.order.is_empty()
        && query.limit.is_none()
        && query.offset.is_none()
        && let [Term::Grouped(inner)] = query.terms.as_mut_slice()
    {
        query = std::mem::take(inner.as_mut());
    }
    query
}

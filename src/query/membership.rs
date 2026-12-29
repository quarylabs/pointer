use super::{Catalog, Expr, GroupKey, HashSet, Parser, Query, Result, Token, Type, Value};
use std::sync::{Arc, OnceLock};
mod correlation;

type QueryResult = Arc<OnceLock<super::Table>>;

// Each enclosing query runs its uncorrelated inputs once, against its own snapshot.
pub(crate) struct Input {
    query: Query,
    result: QueryResult,
    pub(super) term: usize,
    multi_column: bool,
}

impl Input {
    pub(crate) fn materialize(self, catalog: &Catalog) -> Result<()> {
        let table = catalog.query(self.query)?;
        self.result
            .set(table)
            .map_err(|_| "repeated IN input".into())
    }
}

enum Candidates {
    Expressions(Vec<Expr>),
    List(Vec<Expr>, Type),
    Query(QueryResult, Token),
    Bound(HashSet<GroupKey>),
    Rows(RowKeys),
    Unequal {
        fields: Vec<MismatchField>,
        has_null: bool,
        empty: bool,
    },
    Ordered {
        types: Vec<Type>,
        op: Token,
        extreme: Option<Vec<Value>>,
    },
}

struct MismatchField {
    ty: Type,
    first: Option<GroupKey>,
    varied: bool,
}

struct RowKeys {
    types: Vec<Type>,
    complete: HashSet<Vec<GroupKey>>,
    partial: Vec<Vec<GroupKey>>,
}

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

    pub(crate) fn row_membership(&mut self, first: Expr, min: u8, depth: u8) -> Result<Expr> {
        let mut fields = vec![first];
        while self.eat(Token::Comma) && self.peek() != &Token::RParen {
            fields.push(self.expr(0, depth + 1)?);
        }
        self.expect(Token::RParen)?;
        if min > 4 {
            return Err("unexpected row probe".into());
        }
        if min <= 3
            && fields.len() > 1
            && matches!(
                self.peek(),
                Token::Eq | Token::Neq | Token::Lt | Token::LtEq | Token::Gt | Token::GtEq
            )
        {
            let op = self.tokens.next().unwrap();
            let all = self.keyword("all");
            if !all {
                self.require("any")?;
            }
            self.expect(Token::LParen)?;
            if !self.starts_query(0) {
                return Err("expected row comparison subquery".into());
            }
            // As for scalar quantifiers, ALL is NOT ANY with the inverse comparison.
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
            return Ok(Expr::In(Box::new(Predicate {
                probe: fields,
                candidates: self.comparison_input(depth, op, true)?,
                negated: all,
                ty: Type::Null,
            })));
        }
        // Resolve outer references before reporting an unsupported nested tuple value.
        if self.row_references.is_some() && !self.at_keyword(0, "in") && !self.at_keyword(0, "not")
        {
            if let Some(params) = &mut self.parameters {
                params.unsupported_row = true;
            }
            return Ok(Expr::UnsupportedRow);
        }
        self.in_predicate(fields, depth, true)
    }

    pub(crate) fn membership(&mut self, probe: Expr, depth: u8) -> Result<Expr> {
        self.in_predicate(vec![probe], depth, false)
    }

    fn comparison_input(&mut self, depth: u8, op: Token, multi_column: bool) -> Result<Candidates> {
        let previous = self.row_references.take();
        if multi_column {
            self.row_references = Some(vec![]);
        }
        self.outer_depth += depth + 1;
        let windows = self.qualify_windows.take();
        let query = self.query(self.query_depth + 1)?;
        self.row_references = previous;
        self.qualify_windows = windows;
        self.outer_depth -= depth + 1;
        self.expect(Token::RParen)?;
        let result = QueryResult::default();
        self.inputs.push(Input {
            query,
            term: 0,
            multi_column,
            result: result.clone(),
        });
        Ok(Candidates::Query(result, op))
    }

    fn in_predicate(&mut self, probe: Vec<Expr>, depth: u8, require_query: bool) -> Result<Expr> {
        let negated = self.keyword("not");
        self.require("in")?;
        let list = self.eat(Token::LBracket);
        if !list {
            self.expect(Token::LParen)?;
        }
        let candidates = if !list && self.starts_query(0) {
            self.comparison_input(depth, Token::Eq, probe.len() > 1)?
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
    comparison_field_type(field, columns, other, true)
}

fn comparison_field_type(
    field: &Expr,
    columns: &[Type],
    other: Type,
    allow_literal: bool,
) -> Result<Type> {
    let ty = field.ty(columns);
    if ty != Type::Null
        && other != Type::Null
        && (ty == Type::Text) != (other == Type::Text)
        // Equality unpacks the row; preserved tuple fields lose literal coercion.
        && !(allow_literal && matches!(field, Expr::Literal(Value::Text(_))))
    {
        return Err("IN subquery requires an explicit cast".into());
    }
    comparison_type(ty, other)
}

// Ordered tuples have a total order with NULL last, independent of ORDER BY settings.
fn row_order(left: &[Value], right: &[Value]) -> Result<std::cmp::Ordering> {
    for (a, b) in left.iter().zip(right) {
        let order = match (a, b) {
            (Value::Null, Value::Null) => continue,
            (Value::Null, _) => std::cmp::Ordering::Greater,
            (_, Value::Null) => std::cmp::Ordering::Less,
            _ => a.compare(b)?,
        };
        if !order.is_eq() {
            return Ok(order);
        }
    }
    Ok(std::cmp::Ordering::Equal)
}

impl Candidates {
    fn rows(probe: &[Expr], columns: &[Type], table: &super::Table, op: &Token) -> Result<Self> {
        if *op == Token::Eq {
            return RowKeys::bind(probe, columns, table).map(Self::Rows);
        }
        let types = probe
            .iter()
            .zip(&table.types)
            .map(|(field, &other)| comparison_field_type(field, columns, other, false))
            .collect::<Result<Vec<_>>>()?;
        if *op != Token::Neq {
            // Only the maximum can witness < ANY or <= ANY; use the minimum for > and >=.
            let better = if matches!(op, Token::Lt | Token::LtEq) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            };
            let mut extreme: Option<Vec<Value>> = None;
            for row in &table.data.rows {
                let values = row
                    .iter()
                    .zip(&types)
                    .map(|(v, &ty)| coerce(v.clone(), ty))
                    .collect::<Result<Vec<_>>>()?;
                if let Some(current) = &extreme
                    && row_order(&values, current)? != better
                {
                    continue;
                }
                extreme = Some(values);
            }
            return Ok(Self::Ordered {
                types,
                op: op.clone(),
                extreme,
            });
        }

        // A mismatch in any column witnesses <> ANY. Two distinct non-NULL
        // candidates in one column rule out every non-NULL probe there.
        let mut fields: Vec<_> = types
            .into_iter()
            .map(|ty| MismatchField {
                ty,
                first: None,
                varied: false,
            })
            .collect();
        let mut has_null = false;
        for row in &table.data.rows {
            for (field, value) in fields.iter_mut().zip(row) {
                let value = coerce(value.clone(), field.ty)?;
                if value == Value::Null {
                    has_null = true;
                } else if let Some(first) = &field.first {
                    field.varied |= *first != GroupKey::new(&value);
                } else {
                    field.first = Some(GroupKey::new(&value));
                }
            }
        }
        Ok(Self::Unequal {
            fields,
            has_null,
            empty: table.data.rows.is_empty(),
        })
    }
}

impl RowKeys {
    fn bind(probe: &[Expr], columns: &[Type], table: &super::Table) -> Result<Self> {
        let types = probe
            .iter()
            .zip(&table.types)
            .map(|(field, &other)| query_type(field, columns, other))
            .collect::<Result<Vec<_>>>()?;
        let mut complete = HashSet::new();
        let mut partial = vec![];
        for row in &table.data.rows {
            let key = row
                .iter()
                .zip(&types)
                .map(|(v, &ty)| Ok(GroupKey::new(&coerce(v.clone(), ty)?)))
                .collect::<Result<Vec<_>>>()?;
            if key.contains(&GroupKey::Null) {
                partial.push(key);
            } else {
                complete.insert(key);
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
        let has_null = probe.contains(&GroupKey::Null);
        if !has_null && self.complete.contains(&probe) {
            return Ok(Value::Bool(!negated));
        }
        // A NULL comparison yields unknown only if no other field rules out that row.
        let compatible = |key: &Vec<GroupKey>| {
            probe
                .iter()
                .zip(key)
                .all(|(a, b)| *a == GroupKey::Null || *b == GroupKey::Null || a == b)
        };
        if self.partial.iter().any(compatible) || (has_null && self.complete.iter().any(compatible))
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

    pub(crate) fn depends_only_on(&self, slot: usize) -> bool {
        self.probe.iter().all(|field| field.depends_only_on(slot))
            && match &self.candidates {
                Candidates::Query(..)
                | Candidates::Bound(_)
                | Candidates::Rows(_)
                | Candidates::Unequal { .. }
                | Candidates::Ordered { .. } => true,
                Candidates::Expressions(xs) | Candidates::List(xs, _) => {
                    xs.iter().all(|x| x.depends_only_on(slot))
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
            Candidates::Query(result, op) => {
                let table = result.get().ok_or("unresolved IN query")?;
                if table.types.len() != self.probe.len() {
                    return Err("IN subquery column count mismatch".into());
                }
                if self.probe.len() > 1 {
                    self.candidates = Candidates::rows(&self.probe, columns, table, op)?;
                    return Ok(());
                }
                ty = query_type(&self.probe[0], columns, table.types[0])?;
                let mut keys = HashSet::new();
                for row in &table.data.rows {
                    keys.insert(GroupKey::new(&coerce(row[0].clone(), ty)?));
                }
                self.candidates = Candidates::Bound(keys);
            }
            Candidates::Bound(_)
            | Candidates::Rows(_)
            | Candidates::Unequal { .. }
            | Candidates::Ordered { .. } => {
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
            Candidates::Query(..) => return Err("unbound IN query".into()),
            Candidates::Ordered { types, op, extreme } => {
                let probe = self
                    .probe
                    .iter()
                    .zip(types)
                    .map(|(field, &ty)| coerce(field.eval(row)?, ty))
                    .collect::<Result<Vec<_>>>()?;
                let Some(extreme) = extreme else {
                    return Ok(Value::Bool(self.negated));
                };
                let order = row_order(&probe, extreme)?;
                let matched = match op {
                    Token::Lt => order.is_lt(),
                    Token::LtEq => order.is_le(),
                    Token::Gt => order.is_gt(),
                    Token::GtEq => order.is_ge(),
                    _ => unreachable!(),
                };
                (matched, false)
            }
            Candidates::Unequal {
                fields,
                has_null,
                empty,
            } => {
                let mut mismatch = false;
                let mut unknown = *has_null;
                for (expr, field) in self.probe.iter().zip(fields) {
                    let value = coerce(expr.eval(row)?, field.ty)?;
                    if value == Value::Null {
                        unknown |= !empty;
                    } else {
                        mismatch |= field.varied
                            || field
                                .first
                                .as_ref()
                                .is_some_and(|key| *key != GroupKey::new(&value));
                    }
                }
                (mismatch, unknown)
            }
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

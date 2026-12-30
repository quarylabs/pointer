use super::{
    Catalog, Expr, GroupKey, HashSet, InputType, Parser, Query, Result, Token, Type, Value,
};
use std::sync::{Arc, OnceLock};

type Column = Arc<OnceLock<(Type, Vec<Value>)>>;

// Each enclosing query runs its uncorrelated inputs once, against its own snapshot.
pub(crate) struct Input {
    query: Query,
    column: Column,
}

impl Input {
    pub(super) fn reads_table(&self, catalog: &Catalog) -> bool {
        self.query.reads_table(catalog)
    }

    pub(crate) fn materialize(self, catalog: &Catalog) -> Result<()> {
        self.resolve(catalog, false)
    }

    pub(super) fn bind_schema(self, catalog: &Catalog) -> Result<()> {
        // A sibling UNION branch must not determine an unresolved input's
        // comparison type. Still bind every branch and validate its width.
        let unresolved = self.query.untyped_input();
        self.resolve(catalog, unresolved)
    }

    fn resolve(self, catalog: &Catalog, unresolved: bool) -> Result<()> {
        let table = catalog.query(self.query)?;
        let [ty] = table.types.as_slice() else {
            return Err("IN query must return one column".into());
        };
        let ty = if unresolved { Type::Null } else { *ty };
        let data: Vec<_> = table.data.rows.into_iter().flatten().collect();
        self.column
            .set((ty, data))
            .map_err(|_| "repeated IN input".into())
    }
}

impl Query {
    fn untyped_input(&self) -> bool {
        self.terms.iter().any(|term| match term {
            super::Term::Grouped(query) => query.untyped_input(),
            super::Term::Values(rows) => rows
                .iter()
                .any(|row| matches!(row.as_slice(), [Expr::Parameter(_)])),
            super::Term::Select { items, .. } => matches!(
                items.as_slice(),
                [super::Item::Expression(Expr::Parameter(_), _)]
            ),
            _ => false,
        })
    }
}

enum Candidates {
    Expressions(Vec<Expr>),
    List(Vec<Expr>, Type),
    Query(Column),
    Bound(HashSet<GroupKey>),
}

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

    pub(crate) fn membership(&mut self, probe: Expr, depth: u8) -> Result<Expr> {
        self.has_membership = true;
        let negated = self.keyword("not");
        self.require("in")?;
        let list = self.eat(Token::LBracket);
        if !list {
            self.expect(Token::LParen)?;
        }
        let candidates = if !list && self.starts_query(0) {
            self.outer_depth += depth + 1;
            let windows = self.qualify_windows.take();
            let query = self.query(self.query_depth + 1)?;
            self.qualify_windows = windows;
            self.outer_depth -= depth + 1;
            self.expect(Token::RParen)?;
            let column = Column::default();
            self.inputs.push(Input {
                query,
                column: column.clone(),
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
    pub(super) fn infer_parameters(&self, binder: &mut super::SourceParameters) -> Option<Type> {
        let mut pending = Vec::new();
        let mut input = InputType::Native(Type::Null);
        let mut operand = |expr: &Expr, input: &mut InputType| {
            if let Expr::Parameter(slot) = expr {
                binder.defer(slot);
                pending.push(slot.clone());
                Some(Type::Null)
            } else {
                let ty = binder.infer(expr)?;
                *input = input.combine(InputType::of(expr, ty), None);
                Some(ty)
            }
        };
        let probe = operand(&self.probe, &mut input)?;
        let ty = match &self.candidates {
            Candidates::Query(column) => comparison_type(probe, column.get()?.0).ok()?,
            Candidates::Expressions(xs) => {
                let mut ty = probe;
                for x in xs {
                    ty = comparison_with(ty, operand(x, &mut input)?, input_type).ok()?;
                }
                ty
            }
            Candidates::List(xs, _) => {
                // A list binds its elements before comparing them with the probe.
                input = InputType::Native(Type::Null);
                let mut element = Type::Null;
                for x in xs {
                    element = comparison_type(element, operand(x, &mut input)?).ok()?;
                }
                if element == Type::Null && !pending.is_empty() {
                    return None;
                }
                comparison_type(probe, element).ok()?;
                element
            }
            Candidates::Bound(_) => return None,
        };
        if ty != Type::Double || !matches!(input, InputType::Decimal(..)) {
            input = InputType::Native(ty);
        }
        for slot in pending {
            binder.coerce(&slot, input)?;
        }
        Some(Type::Bool)
    }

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

    pub(crate) fn depends_only_on(&self, slot: Option<usize>) -> bool {
        self.probe.depends_only_on(slot)
            && match &self.candidates {
                Candidates::Query(_) | Candidates::Bound(_) => true,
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
        bind(&mut self.probe)?;
        let mut ty = self.probe.ty(columns);
        match &mut self.candidates {
            Candidates::Query(column) => {
                let (other, values) = column.get().ok_or("unresolved IN query")?;
                if ty != Type::Null
                    && *other != Type::Null
                    && (ty == Type::Text) != (*other == Type::Text)
                    && !matches!(self.probe, Expr::Literal(Value::Text(_)))
                {
                    return Err("IN subquery requires an explicit cast".into());
                }
                ty = comparison_type(ty, *other)?;
                let mut keys = HashSet::new();
                for value in values {
                    keys.insert(GroupKey::new(&coerce(value.clone(), ty)?));
                }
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
                        if (filter || matches!(self.probe, Expr::Literal(_) | Expr::Decimal(..)))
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

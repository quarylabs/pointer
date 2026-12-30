use super::{Catalog, Expr, GroupKey, HashSet, Parser, Query, Result, Token, Type, Value};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

type QueryResult = Arc<OnceLock<super::Table>>;

// Each enclosing query runs its uncorrelated inputs once, against its own snapshot.
pub(crate) struct Input {
    query: Query,
    result: QueryResult,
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
    Query(QueryResult),
    Bound(HashSet<GroupKey>),
    Rows(RowKeys),
}

struct RowKeys {
    types: Vec<Type>,
    complete: RowIndex,
    partial: HashMap<Vec<usize>, RowIndex>,
}

// Each index contains only the non-NULL columns shared by one RHS pattern.
#[derive(Default)]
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
            self.outer_depth += depth + 1;
            let windows = self.qualify_windows.take();
            let query = self.query(self.query_depth + 1)?;
            self.qualify_windows = windows;
            self.outer_depth -= depth + 1;
            self.expect(Token::RParen)?;
            let result = QueryResult::default();
            self.inputs.push(Input {
                query,
                result: result.clone(),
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

    pub(crate) fn depends_only_on(&self, slot: Option<usize>) -> bool {
        self.probe.iter().all(|field| field.depends_only_on(slot))
            && match &self.candidates {
                Candidates::Query(_) | Candidates::Bound(_) | Candidates::Rows(_) => true,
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
            Candidates::Query(result) => {
                let table = result.get().ok_or("unresolved IN query")?;
                if table.types.len() != self.probe.len() {
                    return Err("IN subquery column count mismatch".into());
                }
                if self.probe.len() > 1 {
                    self.candidates = Candidates::Rows(RowKeys::bind(&self.probe, columns, table)?);
                    return Ok(());
                }
                ty = query_type(&self.probe[0], columns, table.types[0])?;
                let mut keys = HashSet::new();
                for row in &table.data.rows {
                    keys.insert(GroupKey::new(&coerce(row[0].clone(), ty)?));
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

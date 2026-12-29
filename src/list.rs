use super::{Expr, Parser, Result, Token, Type, Value};
use std::{cmp::Ordering, fmt, sync::Arc};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct List {
    pub(crate) ty: Type,
    pub(crate) values: Vec<Value>,
}

impl List {
    pub fn as_slice(&self) -> &[Value] {
        &self.values
    }

    pub(crate) fn build(ty: Type, values: Vec<Value>) -> Result<Value> {
        let child = ty.child()?;
        Self::convert(ty, values, |v| v.cast(child))
    }

    pub(crate) fn convert(
        ty: Type,
        values: Vec<Value>,
        cast: impl FnMut(Value) -> Result<Value>,
    ) -> Result<Value> {
        let values = values.into_iter().map(cast).collect::<Result<_>>()?;
        Ok(Value::List(Arc::new(Self { ty, values })))
    }

    pub(crate) fn compare(&self, other: &Self) -> Result<Ordering> {
        for (a, b) in self.values.iter().zip(&other.values) {
            let order = match (a, b) {
                (Value::Null, Value::Null) => Ordering::Equal,
                (Value::Null, _) => Ordering::Greater,
                (_, Value::Null) => Ordering::Less,
                _ => a.compare_promoted(b)?,
            };
            if !order.is_eq() {
                return Ok(order);
            }
        }
        Ok(self.values.len().cmp(&other.values.len()))
    }
}

impl fmt::Display for List {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "[")?;
        for (i, v) in self.values.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            if let Value::Text(s) = v
                && (s.is_empty()
                    || s.eq_ignore_ascii_case("NULL")
                    || s.trim() != s
                    || s.contains([',', ':', '=', '{', '}', '[', ']', '\'', '"', '\\']))
            {
                write!(f, "'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))?;
            } else if let Value::Timestamp(t) = v
                && t.date().finite()
            {
                write!(f, "'{t}'")?;
            } else {
                write!(f, "{v}")?;
            }
        }
        write!(f, "]")
    }
}

#[derive(Clone, Copy)]
pub(super) enum ListFn {
    Pack,
    Range,
    GenerateSeries,
    Extract,
    Slice { open_start: bool, open_end: bool },
    Length,
    Contains,
    HasAny,
    HasAll,
    Position,
    Append,
    Prepend,
    Concat,
    Pipe,
    Reverse,
    Flatten,
}

impl Parser {
    pub(super) fn list_expr(&mut self, depth: u8) -> Result<Option<Expr>> {
        let mut push_front = false;
        let (op, end) = if self.eat(Token::LBracket) {
            (ListFn::Pack, Token::RBracket)
        } else if let [Token::Word(w), token, ..] = self.tokens.as_slice()
            && w.quote_style.is_none()
        {
            if !matches!(token, Token::LParen | Token::LBracket) {
                return Ok(None);
            }
            let name = w.value.to_ascii_lowercase();
            let pair = match (name.as_str(), token) {
                ("array", Token::LBracket) => (ListFn::Pack, Token::RBracket),
                (_, Token::LParen) => {
                    let op = match name.as_str() {
                        "list_value" | "list_pack" => ListFn::Pack,
                        "list_extract" | "list_element" | "array_extract" | "array_element" => {
                            ListFn::Extract
                        }
                        "list_slice" | "array_slice" => ListFn::Slice {
                            open_start: false,
                            open_end: false,
                        },
                        "range" => ListFn::Range,
                        "generate_series" => ListFn::GenerateSeries,
                        "array_length" => ListFn::Length,
                        "list_has_any" | "array_has_any" => ListFn::HasAny,
                        "list_has_all" | "array_has_all" => ListFn::HasAll,
                        "list_contains" | "list_has" | "array_contains" | "array_has" => {
                            ListFn::Contains
                        }
                        "list_position" | "array_position" | "list_indexof" | "array_indexof" => {
                            ListFn::Position
                        }
                        "list_append" | "array_append" | "array_push_back" => ListFn::Append,
                        "array_push_front" => {
                            push_front = true;
                            ListFn::Prepend
                        }
                        "list_prepend" | "array_prepend" => ListFn::Prepend,
                        "list_concat" | "array_concat" | "array_cat" => ListFn::Concat,
                        "list_reverse" | "array_reverse" => ListFn::Reverse,
                        "flatten" => ListFn::Flatten,
                        _ => return Ok(None),
                    };
                    (op, Token::RParen)
                }
                _ => return Ok(None),
            };
            self.tokens.next();
            self.tokens.next();
            pair
        } else {
            return Ok(None);
        };
        let mut args = vec![];
        if !self.eat(end.clone()) {
            loop {
                args.push(self.expr(0, depth + 1)?);
                if !self.eat(Token::Comma) || self.peek() == &end {
                    break;
                }
            }
            self.expect(end)?;
        }
        if push_front {
            args.reverse();
        }
        Ok(Some(Expr::ListCall(op, args, Type::Null)))
    }

    pub(super) fn subscript(&mut self, left: Expr, depth: u8) -> Result<Expr> {
        let open_start = self.peek() == &Token::Colon;
        let start = if open_start {
            Expr::Literal(Value::Int(1))
        } else {
            self.expr(0, depth + 1)?
        };
        let mut args = vec![left, start];
        let op = if self.eat(Token::Colon) {
            // DuckDB spells an omitted upper bound with a step as [start:-:step].
            let open_end = self.peek() == &Token::RBracket
                || (self
                    .tokens
                    .as_slice()
                    .starts_with(&[Token::Minus, Token::Colon])
                    && self.eat(Token::Minus));
            args.push(if open_end {
                Expr::Literal(Value::Int(-1))
            } else {
                self.expr(0, depth + 1)?
            });
            if self.eat(Token::Colon) {
                args.push(self.expr(0, depth + 1)?);
            }
            ListFn::Slice {
                open_start,
                open_end,
            }
        } else {
            ListFn::Extract
        };
        self.expect(Token::RBracket)?;
        Ok(Expr::ListCall(op, args, Type::Null))
    }
}

impl Expr {
    pub(super) fn coerce(&mut self, ty: Type) {
        let input = std::mem::replace(self, Self::Literal(Value::Null));
        *self = Self::Cast(Box::new(input), ty, false);
    }
}

fn membership_type(a: Type, b: Type) -> Type {
    match (a, b) {
        (Type::List(..), Type::List(..)) => {
            membership_type(a.child().unwrap(), b.child().unwrap()).list()
        }
        (Type::Bool, t) | (t, Type::Bool) if t.integer() => t,
        (Type::Float, t) | (t, Type::Float) if t.integer() || matches!(t, Type::Decimal(..)) => {
            Type::Float
        }
        _ => a.common(b),
    }
}

impl ListFn {
    pub(super) fn bind(self, args: &mut [Expr], columns: &[Type]) -> Result<Type> {
        use ListFn::*;
        let n = args.len();
        let valid = match self {
            Pack => true,
            Range | GenerateSeries => (1..=3).contains(&n),
            Concat => n >= 1,
            Length => matches!(n, 1 | 2),
            Slice { .. } => matches!(n, 3 | 4),
            Reverse | Flatten => n == 1,
            _ => n == 2,
        };
        if !valid {
            return Err("wrong number of arguments to list function".into());
        }
        let types: Vec<_> = args.iter().map(|a| a.ty(columns)).collect();
        if matches!(self, Range | GenerateSeries) {
            if matches!(types.as_slice(), [Type::Text, Type::Text, Type::Text]) {
                return Err("ambiguous range arguments".into());
            }
            for (arg, ty) in args.iter_mut().zip(types) {
                if !matches!(
                    ty,
                    Type::Null
                        | Type::TinyInt
                        | Type::SmallInt
                        | Type::Int
                        | Type::BigInt
                        | Type::UTinyInt
                        | Type::USmallInt
                        | Type::UInt
                ) && !matches!(arg, Expr::Literal(Value::Text(_)))
                {
                    return Err("expected BIGINT range argument".into());
                }
                arg.coerce(Type::BigInt);
            }
            return Ok(Type::BigInt.list());
        }
        if matches!(self, Pack) {
            // Bare string literals can be converted to the other elements' type.
            let inferred = args
                .iter()
                .zip(&types)
                .filter(|(arg, _)| !matches!(arg, Expr::Literal(Value::Text(_))))
                .fold(Type::Null, |t, (_, other)| t.common(*other));
            let child = if inferred == Type::Null {
                types.into_iter().fold(Type::Null, Type::common)
            } else {
                inferred
            };
            if child == Type::Mixed {
                return Err("incompatible list elements".into());
            }
            let ty = child.list();
            if ty == Type::Mixed {
                return Err("list depth limit".into());
            }
            return Ok(ty);
        }
        if matches!(self, HasAny | HasAll) {
            use super::value::Leaf;
            let ty = membership_type(types[0], types[1]);
            if ty != Type::Null {
                ty.child()?;
            }
            for (arg, input) in args.iter_mut().zip(types) {
                if input != ty {
                    // The existing BOOLEAN cast supports unsigned integers directly.
                    if let Type::List(Leaf::Bool, depth) = input {
                        arg.coerce(Type::List(Leaf::UTinyInt, depth));
                    }
                    arg.coerce(ty);
                }
            }
            return Ok(Type::Bool);
        }
        if matches!(self, Concat | Pipe) {
            let ty = types.into_iter().fold(Type::Null, Type::common);
            if ty != Type::Null {
                ty.child()?;
            }
            return Ok(ty);
        }
        let index = usize::from(matches!(self, Prepend));
        let list = types[index];
        let child = if list == Type::Null {
            Type::Null
        } else {
            list.child()?
        };
        match self {
            Append | Prepend | Contains | Position => {
                let common = child.common(types[1 - index]);
                let result = common.list();
                if result == Type::Mixed {
                    return Err("incompatible list element".into());
                }
                if matches!(self, Contains | Position) {
                    args[0].coerce(result);
                    args[1].coerce(common);
                    return Ok(if matches!(self, Contains) {
                        Type::Bool
                    } else {
                        Type::BigInt
                    });
                }
                Ok(result)
            }
            Reverse => Ok(list),
            Flatten => {
                if child != Type::Null {
                    child.child()?;
                }
                Ok(if child == Type::Null { list } else { child })
            }
            Extract | Slice { .. } | Length => {
                for (arg, ty) in args[1..].iter_mut().zip(&types[1..]) {
                    if !ty.integer() && *ty != Type::Null {
                        return Err("expected integer list index".into());
                    }
                    arg.coerce(Type::BigInt);
                }
                Ok(match self {
                    Length => Type::BigInt,
                    Extract => child,
                    _ => list,
                })
            }
            _ => unreachable!(),
        }
    }

    pub(super) fn eval(self, args: &[Expr], ty: Type, row: &[Value]) -> Result<Value> {
        use ListFn::*;
        use Value::{BigInt, Bool, Null};
        let mut values = args
            .iter()
            .map(|a| a.eval(row))
            .collect::<Result<Vec<_>>>()?;
        match self {
            Range | GenerateSeries => return range(&values, matches!(self, GenerateSeries), ty),
            Pack => return List::build(ty, values),
            HasAny | HasAll => {
                use super::query::GroupKey;
                use std::collections::HashSet;
                if values.contains(&Null) {
                    return Ok(Null);
                }
                let [Value::List(left), Value::List(right)] = values.as_slice() else {
                    return Err("expected two lists".into());
                };
                let mut probes = right.values.iter().filter(|v| **v != Null).peekable();
                if probes.peek().is_none() {
                    return Ok(Bool(matches!(self, HasAll)));
                }
                let keys: HashSet<_> = left
                    .values
                    .iter()
                    .filter(|v| **v != Null)
                    .map(GroupKey::new)
                    .collect();
                let contains = |v: &Value| keys.contains(&GroupKey::new(v));
                return Ok(Bool(if matches!(self, HasAll) {
                    probes.all(contains)
                } else {
                    probes.any(contains)
                }));
            }
            Concat | Pipe => {
                if ty == Type::Null || (matches!(self, Pipe) && values.contains(&Null)) {
                    return Ok(Null);
                }
                return concat(ty, values);
            }
            Append | Prepend => {
                if matches!(self, Prepend) {
                    values.swap(0, 1)
                }
                let item = values.pop().unwrap();
                let mut items = elements(values.pop().unwrap())?;
                if matches!(self, Prepend) {
                    items.insert(0, item)
                } else {
                    items.push(item)
                }
                return List::build(ty, items);
            }
            _ => {}
        }
        if values[0] == Null {
            return Ok(Null);
        }
        let mut items = elements(std::mem::replace(&mut values[0], Null))?;
        let len = items.len() as i64;
        if matches!(self, Position | Contains) {
            let needle = &values[1];
            if matches!(self, Contains) && *needle == Null && !items.is_empty() {
                return Ok(Null);
            }
            for (i, v) in items.iter().enumerate() {
                let equal = if *needle == Null || *v == Null {
                    v == needle
                } else {
                    v.compare(needle)?.is_eq()
                };
                if equal {
                    return Ok(if matches!(self, Position) {
                        BigInt(i as i64 + 1)
                    } else {
                        Bool(true)
                    });
                }
            }
            return Ok(if matches!(self, Position) {
                Null
            } else {
                Bool(false)
            });
        }
        if values[1..].contains(&Null) {
            return Ok(Null);
        }
        match self {
            Flatten => concat(ty, items),
            Reverse => {
                items.reverse();
                List::build(ty, items)
            }
            Length => {
                if values.len() == 2 && values[1] != BigInt(1) {
                    return Err("array_length only supports dimension 1".into());
                }
                Ok(BigInt(len))
            }
            Extract => {
                let i = index(&values[1], len)?;
                Ok(if (1..=len).contains(&i) {
                    items.swap_remove(i as usize - 1)
                } else {
                    Null
                })
            }
            Slice {
                open_start,
                open_end,
            } => {
                let step = match values.get(3) {
                    Some(BigInt(n)) => *n,
                    None => 1,
                    _ => return Err("invalid step".into()),
                };
                if step == 0 {
                    return Err("slice step cannot be zero".into());
                }
                let start = if open_start && step < 0 {
                    len
                } else {
                    index(&values[1], len)?
                };
                let end = if open_end && step < 0 {
                    1
                } else {
                    index(&values[2], len)?
                };
                let (lo, hi) = if step < 0 { (end, start) } else { (start, end) };
                let range = (lo - 1).clamp(0, len) as usize..hi.clamp(0, len) as usize;
                let mut result = items.get(range).unwrap_or_default().to_vec();
                if step < 0 {
                    result.reverse()
                }
                List::build(
                    ty,
                    result
                        .into_iter()
                        .step_by(step.unsigned_abs() as usize)
                        .collect(),
                )
            }
            _ => unreachable!(),
        }
    }
}

const MAX_LIST_LENGTH: usize = 1_000_000;

fn range(args: &[Value], inclusive: bool, ty: Type) -> Result<Value> {
    use Value::BigInt;
    if args.contains(&Value::Null) {
        return Ok(Value::Null);
    }
    let (start, stop, step) = match args {
        [BigInt(stop)] => (0, *stop, 1),
        [BigInt(start), BigInt(stop)] => (*start, *stop, 1),
        [BigInt(start), BigInt(stop), BigInt(step)] => (*start, *stop, *step),
        _ => return Err("invalid range arguments".into()),
    };
    // The full inclusive BIGINT span can contain 2^64 values.
    let distance = start.abs_diff(stop) as u128;
    let count = if step == 0 || (step > 0 && start > stop) || (step < 0 && start < stop) {
        0
    } else {
        (distance + u128::from(inclusive)).div_ceil(step.unsigned_abs() as u128)
    };
    if count > MAX_LIST_LENGTH as u128 {
        return Err("list length limit".into());
    }
    let mut values = Vec::new();
    values
        .try_reserve_exact(count as usize)
        .map_err(|_| "list allocation failed")?;
    for i in 0..count as i128 {
        values.push(BigInt((start as i128 + i * step as i128) as i64));
    }
    Ok(Value::List(Arc::new(List { ty, values })))
}

fn index(value: &Value, len: i64) -> Result<i64> {
    let Value::BigInt(i) = value else {
        return Err("invalid list index".into());
    };
    Ok(if *i < 0 { len + 1 + *i } else { *i })
}

fn elements(value: Value) -> Result<Vec<Value>> {
    match value {
        Value::Null => Ok(vec![]),
        Value::List(l) => Ok(Arc::unwrap_or_clone(l).values),
        _ => Err("expected list".into()),
    }
}

fn concat(ty: Type, values: Vec<Value>) -> Result<Value> {
    let mut items = vec![];
    for value in values {
        let more = elements(value)?;
        if items.len() + more.len() > MAX_LIST_LENGTH {
            return Err("list length limit".into());
        }
        items.extend(more);
    }
    List::build(ty, items)
}

// The row limit alone cannot bound variable-width nested results.
#[derive(Default)]
pub(super) struct Budget(usize);

impl Budget {
    pub(super) fn charge(&mut self, value: &Value) -> Result<()> {
        self.0 += size_of::<Value>();
        match value {
            Value::List(l) => {
                for child in &l.values {
                    self.charge(child)?;
                }
            }
            Value::Text(s) => self.0 += s.len(),
            Value::BigNum(n) => self.0 += size_of_val(n.as_ref()) + n.bits().div_ceil(8) as usize,
            Value::Decimal(n) => {
                self.0 += size_of_val(n.as_ref()) + n.coefficient.bits().div_ceil(8) as usize
            }
            _ => {}
        }
        if self.0 > 32 * 1024 * 1024 {
            return Err("list materialization limit".into());
        }
        Ok(())
    }
}

#[test]
fn wide_numeric_payloads_count_toward_the_limit() {
    let n = num_bigint::BigInt::from(1) << 8192usize;
    for v in [
        Value::BigNum(Box::new(n.clone())),
        Value::Decimal(Box::new(super::Decimal {
            coefficient: n,
            width: 2500,
            scale: 0,
        })),
    ] {
        let mut budget = Budget(32 * 1024 * 1024 - 1024);
        assert!(budget.charge(&v).is_err());
    }
}

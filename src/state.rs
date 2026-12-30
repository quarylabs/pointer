use crate::{Result, Type, Value};

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) enum StateKind {
    Product,
    BoolAnd,
    BoolOr,
}

impl StateKind {
    pub fn result(self) -> Type {
        match self {
            Self::Product => Type::Double,
            Self::BoolAnd | Self::BoolOr => Type::Bool,
        }
    }

    pub fn export(self, value: Value) -> Result<Value> {
        Ok(Value::State(match (self, value) {
            (_, Value::Null) => return Ok(Value::Null),
            (Self::Product, Value::Real(x)) => State::Product(x),
            (Self::BoolAnd, Value::Bool(x)) => State::BoolAnd(x),
            (Self::BoolOr, Value::Bool(x)) => State::BoolOr(x),
            _ => return Err("invalid aggregate accumulator".into()),
        }))
    }
}

// NULL is the empty accumulator. Non-empty states retain their reduction
// even when two reductions have identical physical and result types.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum State {
    Product(f64),
    BoolAnd(bool),
    BoolOr(bool),
}

impl State {
    pub(crate) fn kind(self) -> StateKind {
        match self {
            Self::Product(_) => StateKind::Product,
            Self::BoolAnd(_) => StateKind::BoolAnd,
            Self::BoolOr(_) => StateKind::BoolOr,
        }
    }

    pub(crate) fn finalize(self) -> Value {
        match self {
            Self::Product(x) => Value::Real(x),
            Self::BoolAnd(x) | Self::BoolOr(x) => Value::Bool(x),
        }
    }

    pub(crate) fn combine(left: Value, right: Value) -> Result<Value> {
        use Value::{Null, State as S};
        Ok(match (left, right) {
            (Null, x @ (Null | S(_))) | (x @ S(_), Null) => x,
            (S(Self::Product(x)), S(Self::Product(y))) => S(Self::Product(x * y)),
            (S(Self::BoolAnd(x)), S(Self::BoolAnd(y))) => S(Self::BoolAnd(x && y)),
            (S(Self::BoolOr(x)), S(Self::BoolOr(y))) => S(Self::BoolOr(x || y)),
            _ => return Err("incompatible aggregate states".into()),
        })
    }
}

// UNION widens the physical accumulator, keeping the left logical type
// when both physical types are equal.
pub(crate) fn union_type(left: Type, right: Type) -> Result<Type> {
    use Type::*;
    let (kind, scalar) = match (left, right) {
        (State(a), State(b)) if a != b => {
            return Err("incompatible aggregate states in UNION".into());
        }
        (State(_), State(_)) => return Ok(left),
        (State(k), t) | (t, State(k)) => (k, t),
        _ => unreachable!(),
    };
    Ok(match scalar {
        Null => State(kind),
        t if t == kind.result() => left,
        Text => Text,
        Bool | TinyInt | SmallInt | Int | BigInt | HugeInt | Float | Double
            if kind == StateKind::Product =>
        {
            State(kind)
        }
        TinyInt | SmallInt | Int | BigInt | HugeInt | Float | Double => scalar,
        _ => return Err("incompatible aggregate state in UNION".into()),
    })
}

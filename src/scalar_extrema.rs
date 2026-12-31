use super::{Expr, InferredType, Result, Type, Value};
use std::cmp::Ordering;

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Least,
    Greatest,
}

impl Kind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Least => "least",
            Self::Greatest => "greatest",
        }
    }

    pub(super) fn result_type(self, args: &[Expr], columns: &[Type]) -> Result<Type> {
        let ty = args
            .iter()
            .map(|arg| InferredType::of(arg, columns))
            .reduce(|a, b| match (a.resolve(), b.resolve()) {
                (Type::Float, n) | (n, Type::Float) if n.integer() => {
                    InferredType::Typed(Type::Float)
                }
                _ => a.combine(b),
            })
            .expect("extrema require at least one argument")
            .resolve();
        if ty.integer() || matches!(ty, Type::Null | Type::Float | Type::Double) {
            Ok(ty)
        } else {
            Err(format!("{} requires numeric arguments", self.name()))
        }
    }

    pub(super) fn eval(self, args: &[Expr], ty: Type, row: &[Value]) -> Result<Value> {
        let better = match self {
            Self::Least => Ordering::Less,
            Self::Greatest => Ordering::Greater,
        };
        let mut best = Value::Null;
        for arg in args {
            let candidate = arg.eval(row)?.cast(ty)?;
            if candidate == Value::Null {
                continue;
            }
            // SQL comparison ranks NaN last; strict improvement keeps the first signed zero.
            if best == Value::Null || candidate.compare(&best)? == better {
                best = candidate;
            }
        }
        Ok(best)
    }
}

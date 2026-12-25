use super::{Expr, Result, Value};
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

    pub(super) fn eval(self, args: &[Expr], row: &[Value]) -> Result<Value> {
        let better = match self {
            Self::Least => Ordering::Less,
            Self::Greatest => Ordering::Greater,
        };
        let mut best = Value::Null;
        for arg in args {
            let candidate = arg.eval(row)?;
            match candidate {
                Value::Null => continue,
                Value::Float(_) => {}
                _ => return Err(format!("{} supports only FLOAT arguments", self.name())),
            }
            // SQL comparison ranks NaN last; strict improvement keeps the first signed zero.
            if best == Value::Null || candidate.compare(&best)? == better {
                best = candidate;
            }
        }
        Ok(best)
    }
}

use super::{Expr, Result, Type, Value};
use num_traits::Float;

#[derive(Clone, Copy)]
pub(crate) enum Cosine {
    ArraySimilarity,
    ArrayDistance,
    ListSimilarity,
    ListDistance,
}

impl Cosine {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ArraySimilarity => "array_cosine_similarity",
            Self::ArrayDistance => "array_cosine_distance",
            Self::ListSimilarity => "list_cosine_similarity",
            Self::ListDistance => "list_cosine_distance",
        }
    }

    pub(super) fn bind(self, args: &mut [Expr], types: [Type; 2]) -> Result<Type> {
        let name = self.name();
        let fixed = matches!(self, Self::ArraySimilarity | Self::ArrayDistance);
        let mut width = None;
        let mut children = [Type::Null; 2];
        if types == [Type::Null; 2] {
            return Err(format!("{name}: ambiguous argument types").into());
        }
        for (ty, child) in types.into_iter().zip(&mut children) {
            if ty == Type::Null {
                continue;
            }
            if fixed {
                let Some(n) = ty.width() else {
                    return Err(
                        format!("{name}: Arguments must be arrays of FLOAT or DOUBLE").into(),
                    );
                };
                if width.replace(n).is_some_and(|m| m != n) {
                    return Err(format!("{name}: Array arguments must be of the same size").into());
                }
            }
            *child = ty.child()?;
            if !child.integer()
                && !matches!(
                    child,
                    Type::Null | Type::Decimal(..) | Type::BigNum | Type::Float | Type::Double
                )
            {
                return Err(format!("{name}: expected numeric elements").into());
            }
        }
        let ty = match children {
            [Type::BigNum, Type::Decimal(..)] | [Type::Decimal(..), Type::BigNum] => Type::Double,
            [Type::Float, other] | [other, Type::Float]
                if !matches!(other, Type::Double | Type::BigNum) =>
            {
                Type::Float
            }
            [a, b] if !fixed || types.contains(&Type::Null) || a.common(b) == Type::Double => {
                Type::Double
            }
            _ => return Err(format!("{name}: Arguments must be arrays of FLOAT or DOUBLE").into()),
        };
        let target = width.map_or_else(|| ty.list(), |n| ty.array(n));
        for (arg, input) in args.iter_mut().zip(types) {
            if input != target {
                arg.coerce(target);
            }
        }
        Ok(ty)
    }

    pub(super) fn eval(self, args: &[Value], ty: Type) -> Result<Value> {
        if args.contains(&Value::Null) {
            return Ok(Value::Null);
        }
        let name = self.name();
        let left = elements(&args[0], ty, name, "left")?;
        let right = elements(&args[1], ty, name, "right")?;
        if left.len() != right.len() {
            return Err(format!(
                "{name}: list dimensions must be equal, got left length '{}' and right length '{}'",
                left.len(),
                right.len()
            )
            .into());
        }
        if left.is_empty() {
            return Ok(Value::Null);
        }
        let pairs = left.iter().zip(right);
        Ok(if ty == Type::Float {
            Value::Float(self.compute(pairs.map(|(x, y)| match (x, y) {
                (Value::Float(x), Value::Float(y)) => (*x, *y),
                _ => unreachable!("bound FLOAT elements"),
            })))
        } else {
            Value::Real(self.compute(pairs.map(|(x, y)| match (x, y) {
                (Value::Real(x), Value::Real(y)) => (*x, *y),
                _ => unreachable!("bound DOUBLE elements"),
            })))
        })
    }

    fn compute<T: Float>(self, pairs: impl Iterator<Item = (T, T)> + Clone) -> T {
        let (mut dot, mut product) = moments(pairs.clone());
        if !dot.is_finite() || !product.is_finite() || product < T::min_positive_value() {
            // Divide directly: the reciprocal of a subnormal scale can overflow.
            let (a, b) = pairs
                .clone()
                .fold((T::zero(), T::zero()), |(a, b), (x, y)| {
                    (a.max(x.abs()), b.max(y.abs()))
                });
            if a.is_zero() || b.is_zero() || !a.is_finite() || !b.is_finite() {
                return T::nan();
            }
            (dot, product) = moments(pairs.map(|(x, y)| (x / a, y / b)));
        }
        let similarity = num_traits::clamp(dot / product.sqrt(), -T::one(), T::one());
        match self {
            Self::ArraySimilarity | Self::ListSimilarity => similarity,
            Self::ArrayDistance | Self::ListDistance => T::one() - similarity,
        }
    }
}

fn elements<'a>(value: &'a Value, ty: Type, name: &str, side: &str) -> Result<&'a [Value]> {
    let (Value::List(list) | Value::Array(list)) = value else {
        return Err("expected vector".into());
    };
    for element in list.as_slice() {
        if matches!(element, Value::Null) {
            return Err(format!("{name}: {side} argument can not contain NULL values").into());
        }
        if element.ty() != ty {
            return Err(format!("{name}: unexpected element type").into());
        }
    }
    Ok(list.as_slice())
}

fn moments<T: Float>(pairs: impl Iterator<Item = (T, T)>) -> (T, T) {
    let (mut dot, mut left, mut right) = (T::zero(), T::zero(), T::zero());
    for (x, y) in pairs {
        dot = dot + x * y;
        left = left + x * x;
        right = right + y * y;
    }
    (dot, left * right)
}

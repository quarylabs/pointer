use crate::{Expr, Result, Type, Value, query};
use Value::{Null, Real};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Reduction {
    Count,
    First,
    Last,
    AnyValue,
    Collect,
    Min,
    Max,
    Sum,
    Avg,
    FSum,
    FAvg,
    Product,
    BoolAnd,
    BoolOr,
    BitAnd,
    BitOr,
    BitXor,
    StringAgg,
    VarPop,
    VarSamp,
    StddevPop,
    StddevSamp,
    Sem,
    Median,
    Mad,
}

impl Reduction {
    pub(super) fn wrapper(name: &str) -> Option<Self> {
        Self::common(name.strip_prefix("list_")?)
    }
    fn common(name: &str) -> Option<Self> {
        use Reduction::*;
        Some(match name {
            "count" => Count,
            "first" => First,
            "last" => Last,
            "any_value" => AnyValue,
            "min" => Min,
            "max" => Max,
            "sum" => Sum,
            "avg" => Avg,
            "product" => Product,
            "bool_and" => BoolAnd,
            "bool_or" => BoolOr,
            "bit_and" => BitAnd,
            "bit_or" => BitOr,
            "bit_xor" => BitXor,
            "string_agg" => StringAgg,
            "var_pop" => VarPop,
            "var_samp" => VarSamp,
            "stddev_pop" => StddevPop,
            "stddev_samp" => StddevSamp,
            "sem" => Sem,
            "median" => Median,
            "mad" => Mad,
            _ => return None,
        })
    }

    pub(super) fn named(args: &mut Vec<Expr>) -> Result<Self> {
        let Some(Expr::Literal(Value::Text(name))) = args.get(1) else {
            return Err("list_aggregate requires a literal aggregate name".into());
        };
        let name = name.to_ascii_lowercase();
        let op = match name.as_str() {
            "list" | "array_agg" => Self::Collect,
            "arbitrary" => Self::First,
            "group_concat" => Self::StringAgg,
            "variance" => Self::VarSamp,
            "stddev" => Self::StddevSamp,
            "fsum" | "sumkahan" | "kahan_sum" => Self::FSum,
            "favg" => Self::FAvg,
            _ => Self::common(&name).ok_or("unsupported list aggregate")?,
        };
        args.remove(1);
        Ok(op)
    }

    pub(super) fn bind(self, args: &[Expr], columns: &[Type]) -> Result<Type> {
        use Reduction::*;
        if args.len() != 1
            && !(self == StringAgg && matches!(args, [_, Expr::Literal(Value::Text(_) | Null)]))
        {
            return Err("invalid list aggregate arguments".into());
        }
        let list = args[0].ty(columns);
        let child = if list == Type::Null {
            Type::Null
        } else {
            list.child()?
        };
        let numeric = child.integer()
            || matches!(
                child,
                Type::Null | Type::BigNum | Type::Double | Type::Float | Type::Decimal(..)
            );
        Ok(match self {
            Count => Type::BigInt,
            First | Last | AnyValue | Min | Max => child,
            Collect => list,
            Sum => return query::sum_type(child),
            BoolAnd | BoolOr if matches!(child, Type::Bool | Type::Null) => Type::Bool,
            BitAnd | BitOr | BitXor if child.integer() || child == Type::Null => child,
            StringAgg => Type::Text,
            Median if child == Type::BigNum => child,
            Median | Mad if matches!(child, Type::Decimal(..)) => child,
            Median | Mad if child == Type::Float => Type::Float,
            Avg | FAvg | FSum | Product | VarPop | VarSamp | StddevPop | StddevSamp | Sem
            | Median | Mad
                if numeric =>
            {
                Type::Double
            }
            _ => return Err("incompatible list aggregate input".into()),
        })
    }

    pub(super) fn eval(self, args: &[Value], ty: Type) -> Result<Value> {
        use Reduction::*;
        let Value::List(list) = &args[0] else {
            return Ok(Null);
        };
        let items = list.as_slice();
        let mut values = items.iter().filter(|v| **v != Null);
        match self {
            Count => return Ok(Value::BigInt(values.count() as i64)),
            First => return Ok(items.first().cloned().unwrap_or(Null)),
            Last => return Ok(items.last().cloned().unwrap_or(Null)),
            Collect if !items.is_empty() => return Ok(args[0].clone()),
            _ => {}
        }
        let Some(first) = values.next() else {
            return Ok(Null);
        };
        let mut all = std::iter::once(first).chain(values.clone());
        match self {
            AnyValue => Ok(first.clone()),
            Min | Max => {
                let mut best = first;
                for v in values {
                    let order = v.compare(best)?;
                    if (self == Min && order.is_lt()) || (self == Max && order.is_gt()) {
                        best = v
                    }
                }
                Ok(best.clone())
            }
            Sum | Avg => {
                let sum_ty = if self == Sum {
                    ty
                } else if first.ty() == Type::BigNum {
                    Type::Double
                } else {
                    query::sum_type(first.ty())?
                };
                let mut sum = Null;
                let mut n = 0;
                for v in all {
                    query::add_sum(&mut sum, v.clone(), sum_ty)?;
                    n += 1;
                }
                query::check_sum(&sum)?;
                if self == Avg {
                    Ok(Real(sum.real()? / f64::from(n)))
                } else {
                    Ok(sum)
                }
            }
            FSum | FAvg => {
                let (mut sum, mut correction, mut n) = (0., 0., 0.);
                for v in all {
                    let input = v.real()?;
                    let next = sum + input;
                    let part = next - sum;
                    correction += (sum - (next - part)) + (input - part);
                    sum = next;
                    n += 1.;
                }
                if sum.is_finite() {
                    sum += correction;
                }
                Ok(Real(if self == FAvg { sum / n } else { sum }))
            }
            Product => Ok(Real(all.try_fold(1., |x, v| v.real().map(|y| x * y))?)),
            BoolAnd => Ok(Value::Bool(all.all(|v| *v == Value::Bool(true)))),
            BoolOr => Ok(Value::Bool(all.any(|v| *v == Value::Bool(true)))),
            BitAnd | BitOr | BitXor => {
                let bits = |v: &Value| {
                    v.unsigned()
                        .or_else(|| v.integer().map(|i| i as u128))
                        .ok_or("expected integer")
                };
                let mut result = bits(first)?;
                for v in values {
                    let b = bits(v)?;
                    result = match self {
                        BitAnd => result & b,
                        BitOr => result | b,
                        _ => result ^ b,
                    };
                }
                if ty.unsigned() {
                    Value::UHugeInt(result).cast(ty)
                } else {
                    Value::HugeInt(result as i128).cast(ty)
                }
            }
            StringAgg => {
                let sep = match args.get(1) {
                    Some(Value::Text(s)) => s.as_str(),
                    None => ",",
                    _ => return Ok(Null),
                };
                let mut out = String::new();
                for (i, v) in all.enumerate() {
                    let Value::Text(part) = v.clone().cast(Type::Text)? else {
                        unreachable!()
                    };
                    let prefix = if i == 0 { "" } else { sep };
                    if out.len() + prefix.len() + part.len() > 16 * 1024 * 1024 {
                        return Err("string too large".into());
                    }
                    out.push_str(prefix);
                    out.push_str(&part);
                }
                Ok(Value::Text(out))
            }
            VarPop | VarSamp | StddevPop | StddevSamp | Sem => {
                // Welford's recurrence avoids subtracting large, nearly equal sums.
                let (mut mean, mut m2, mut n) = (0., 0., 0.);
                for v in all {
                    let x = v.real()?;
                    n += 1.;
                    let delta = x - mean;
                    mean += delta / n;
                    m2 += delta * (x - mean);
                }
                let sample = matches!(self, VarSamp | StddevSamp);
                if sample && n == 1. {
                    return Ok(Null);
                }
                let var = m2 / if sample { n - 1. } else { n };
                Ok(Real(match self {
                    Sem => var.sqrt() / n.sqrt(),
                    StddevPop | StddevSamp => var.sqrt(),
                    _ => var,
                }))
            }
            Median | Mad => median(all, ty, self == Mad),
            Count | First | Last | Collect => unreachable!(),
        }
    }
}

fn median<'a>(values: impl Iterator<Item = &'a Value>, ty: Type, mad: bool) -> Result<Value> {
    if ty == Type::BigNum {
        let mut data = values.map(|v| v.scaled(0)).collect::<Result<Vec<_>>>()?;
        let index = (data.len() - 1) / 2;
        data.select_nth_unstable(index);
        return Ok(Value::BigNum(Box::new(data.swap_remove(index))));
    }
    let mut values = values.peekable();
    let integer = values.peek().is_some_and(|v| v.ty().integer());
    if integer || matches!(ty, Type::Decimal(..)) {
        let scale = match ty {
            Type::Decimal(_, s) => s,
            _ => 0,
        };
        use num_bigint::BigInt;
        use num_traits::{Signed, ToPrimitive};
        let mut data = values
            .map(|v| {
                // Keep half units through both medians before converting wide integers.
                let n = v.scaled(scale)?;
                Ok(if integer { n << 1 } else { n })
            })
            .collect::<Result<Vec<_>>>()?;
        let middle = |data: &mut [BigInt]| -> BigInt {
            data.sort_unstable();
            let lo = &data[(data.len() - 1) / 2];
            let hi = &data[data.len() / 2];
            if matches!(ty,Type::Decimal(w,_) if w>38) {
                lo + (hi - lo) / 2
            } else {
                (lo + hi) / 2
            }
        };
        let mut coefficient = middle(&mut data);
        if mad {
            for x in &mut data {
                *x = (&*x - &coefficient).abs()
            }
            coefficient = middle(&mut data);
        }
        let Type::Decimal(width, _) = ty else {
            return Ok(Real(
                coefficient.to_f64().ok_or("median out of range")? / 2.,
            ));
        };
        return Ok(Value::Decimal(Box::new(crate::Decimal {
            coefficient,
            width,
            scale,
        })));
    }
    let mut data = values.map(Value::real).collect::<Result<Vec<_>>>()?;
    let middle = |data: &mut [f64]| {
        data.sort_unstable_by(f64::total_cmp);
        data[(data.len() - 1) / 2].midpoint(data[data.len() / 2])
    };
    let mut result = middle(&mut data);
    if mad {
        for x in &mut data {
            *x = (*x - result).abs()
        }
        result = middle(&mut data);
    }
    Real(result).cast(ty)
}

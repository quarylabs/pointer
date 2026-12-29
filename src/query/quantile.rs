use super::{Expr, Result, Type, Value};
use crate::Decimal;
use num_bigint::BigInt;
use num_traits::{Float, FromPrimitive, ToPrimitive};

pub(crate) struct Quantile {
    argument: Box<Expr>,
    fraction: f64,
    input: Type,
    groups: Vec<Vec<BigInt>>,
}

impl Quantile {
    pub(super) fn new(argument: Expr) -> Self {
        Self {
            argument: Box::new(argument),
            fraction: 0.0,
            input: Type::Null,
            groups: vec![],
        }
    }

    pub(super) fn bind(&mut self, input: Type) -> Result<Type> {
        if !matches!(input, Type::Decimal(..) | Type::Null) {
            return Err("QUANTILE_CONT requires DECIMAL input".into());
        }
        self.fraction = self.argument.eval_constant()?.real()?;
        if !(-1.0..=1.0).contains(&self.fraction) {
            return Err("QUANTILE_CONT fraction must be between -1 and 1".into());
        }
        self.input = input;
        Ok(input)
    }

    pub(super) fn push(&mut self, value: Value, group: usize) -> Result<()> {
        let Value::Decimal(d) = value.cast(self.input)? else {
            return Err("expected DECIMAL".into());
        };
        if self.groups.len() <= group {
            self.groups.resize_with(group + 1, Vec::new);
        }
        self.groups[group].push(d.coefficient);
        Ok(())
    }

    pub(super) fn finish(&mut self, group: usize) -> Value {
        let Some(values) = self.groups.get_mut(group).filter(|v| !v.is_empty()) else {
            return Value::Null;
        };
        let Type::Decimal(width, scale) = self.input else {
            unreachable!()
        };
        let rank = self.fraction.abs() * (values.len() - 1) as f64;
        let order = |a: &BigInt, b: &BigInt| {
            if self.fraction < 0.0 {
                b.cmp(a)
            } else {
                a.cmp(b)
            }
        };
        let (_, lo, rest) = values.select_nth_unstable_by(rank as usize, order);
        let coefficient = if rank.fract() == 0.0 {
            lo.clone()
        } else {
            let hi = rest.iter().min_by(|a, b| order(a, b)).unwrap();
            interpolate(lo, hi, rank.fract(), width)
        };
        Value::Decimal(Box::new(Decimal {
            coefficient,
            width,
            scale,
        }))
    }
}

fn interpolate(lo: &BigInt, hi: &BigInt, d: f64, width: u32) -> BigInt {
    let delta = hi - lo;
    // DuckDB truncates the sum through DECIMAL(18), but the offset for wider types.
    if width <= 18 {
        let (a, b) = (lo.to_i64().unwrap(), hi.to_i64().unwrap());
        const EXACT: i64 = 1 << 53;
        if a.abs().max(b.abs()) <= EXACT {
            return BigInt::from((b as f64 - a as f64).mul_add(d, a as f64) as i64);
        }
        if (b - a).abs() < EXACT {
            let offset = (b - a) as f64 * d;
            let floor = a + offset.floor() as i64;
            return BigInt::from(floor + i64::from(floor < 0 && offset.fract() != 0.0));
        }
    } else {
        let diff = delta.to_f64().unwrap();
        if width <= 38 {
            if delta.to_i128().is_none() {
                return BigInt::from_f64(
                    lo.to_f64()
                        .unwrap()
                        .mul_add(1.0 - d, hi.to_f64().unwrap() * d),
                )
                .unwrap();
            }
            return lo + BigInt::from_f64(diff * d).unwrap();
        }
        if BigInt::from_f64(diff).as_ref() == Some(&delta) {
            return lo + BigInt::from_f64(diff * d).unwrap();
        }
    }
    // Apply the binary fraction exactly when double arithmetic would lose digits.
    let (mantissa, exponent, _) = d.integer_decode();
    let denominator = BigInt::from(1) << (-exponent as usize);
    let offset = delta * mantissa;
    if width <= 18 {
        (lo * &denominator + offset) / denominator
    } else {
        lo + offset / denominator
    }
}

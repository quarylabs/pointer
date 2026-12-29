use super::{
    Error, Expr, Result, Type, Value,
    decimal::{MAX_WIDTH, factor},
};
use num_bigint::BigInt;
use num_traits::Signed;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Mode {
    Trunc,
    Away,
    Even,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Trunc => "trunc",
            Self::Away => "round",
            Self::Even => "round_even",
        }
    }

    pub fn bind(self, args: &[Expr], columns: &[Type]) -> Result<Type> {
        if let Some(p) = args.get(1) {
            let t = p.ty(columns);
            if t != Type::Null && !(t.integer() && t.common(Type::Int) == Type::Int) {
                return Err("precision must be an INTEGER".into());
            }
        }
        let ty = args[0].ty(columns);
        match ty {
            Type::Decimal(w, s) => {
                let p = if let Some(arg) = args.get(1) {
                    if !arg.depends_only_on(None) {
                        return Err("DECIMAL precision must be constant".into());
                    }
                    let Value::Int(p) = arg.eval(&[])?.cast(Type::Int)? else {
                        return Ok(Type::Null);
                    };
                    p
                } else {
                    0
                };
                // Without fractional digits a carry can require another integer digit.
                let carry = self != Self::Trunc && s == 0 && p < 0 && p.unsigned_abs() <= w;
                let width = w + u32::from(carry);
                if width > MAX_WIDTH {
                    return Err("rounded decimal too wide".into());
                }
                Ok(Type::Decimal(width, s.min(p.max(0) as u32)))
            }
            Type::Null => Ok(Type::BigInt),
            Type::Float | Type::Double => Ok(ty),
            // Only TRUNC has native unsigned overloads.
            Type::UTinyInt | Type::USmallInt | Type::UInt if self != Self::Trunc => {
                Ok(Type::BigInt)
            }
            Type::UBigInt if self != Self::Trunc => Ok(Type::HugeInt),
            Type::UHugeInt if self != Self::Trunc => Ok(Type::Double),
            t if t.integer() => Ok(t),
            _ => Err(format!("invalid argument to {}", self.name()).into()),
        }
    }

    pub fn eval(self, x: Value, precision: Value, ty: Type) -> Result<Value> {
        // Explicit NULL arguments have already propagated; unary calls omit precision.
        let p = match precision.cast(Type::Int)? {
            Value::Int(n) => n,
            _ => 0,
        };
        if let Type::Decimal(width, scale) = ty {
            let Value::Decimal(mut d) = x else {
                return Err("expected decimal".into());
            };
            d.coefficient = self.exact(&d.coefficient, d.width, d.scale, p);
            d.width = width;
            d.scale = scale;
            return Ok(Value::Decimal(d));
        }
        if ty.integer() {
            if p >= 0 {
                return x.cast(ty);
            }
            let n = x.exact_integer().ok_or("expected integer")?;
            let rounded = self.exact(&n, 39, 0, p);
            return Value::BigNum(Box::new(rounded)).cast(ty).map_err(|_| {
                Error::Range(if self == Self::Even {
                    "Overflow in ROUND_EVEN of integer"
                } else {
                    "Overflow in ROUND of integer"
                })
            });
        }
        Value::Real(self.float(x.real()?, p)).cast(ty)
    }

    fn exact(self, n: &BigInt, width: u32, scale: u32, p: i32) -> BigInt {
        let restore = p.min(0).unsigned_abs();
        let drop = scale.saturating_sub(p.max(0) as u32) + restore;
        if drop == 0 {
            return n.clone();
        }
        // Bound powers before allocation, including for INT_MIN precision.
        if drop > width {
            return BigInt::ZERO;
        }
        let divisor = factor(drop);
        let mut q = n / &divisor;
        if self != Self::Trunc {
            let twice = (n % &divisor).abs() * 2u8;
            if twice > divisor || (twice == divisor && (self == Self::Away || q.bit(0))) {
                q += n.signum();
            }
        }
        q * factor(restore)
    }

    fn float(self, x: f64, p: i32) -> f64 {
        let factor = 10f64.powf(f64::from(p.unsigned_abs()));
        if p < 0 && factor.is_infinite() && self != Self::Trunc && x.is_finite() {
            return 0.0;
        }
        let scaled = if p < 0 { x / factor } else { x * factor };
        // Multiplication can manufacture a tie (2.675 * 100). Recover the
        // residual with a fused operation while the power of ten is exact.
        let error = if (1..=22).contains(&p) && scaled.fract().abs() == 0.5 {
            x.mul_add(factor, -scaled)
        } else {
            0.0
        };
        let nearest = match self {
            Self::Trunc => scaled.trunc(),
            _ if error < 0.0 => scaled.floor(),
            _ if error > 0.0 => scaled.ceil(),
            Self::Away => scaled.round(),
            Self::Even => scaled.round_ties_even(),
        };
        let result = if p < 0 {
            nearest * factor
        } else {
            nearest / factor
        };
        if result.is_finite() { result } else { x }
    }
}

use super::{Error, Expr, Result, Token, Type, Value, rounding::Mode};

pub(super) fn arithmetic(name: &str) -> Option<Token> {
    Some(match name.to_ascii_lowercase().as_str() {
        "add" => Token::Plus,
        "subtract" => Token::Minus,
        "multiply" => Token::Mul,
        "divide" => Token::DuckIntDiv,
        "mod" => Token::Mod,
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug)]
pub(super) enum NumericFn {
    BitCount,
    Factorial,
    Binom,
    Gcd,
    Lcm,
    Sign,
    SignBit,
    DecimalDivision,
    Floor,
    Ceil,
    Round(Mode),
    Even,
    Pow,
    Sqrt,
    Cbrt,
    Exp,
    Sin,
    Cos,
    Tan,
    Atan,
    Atan2,
    Positive,
}

impl NumericFn {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "bit_count" => Self::BitCount,
            "factorial" => Self::Factorial,
            "binom" => Self::Binom,
            "gcd" | "greatest_common_divisor" => Self::Gcd,
            "lcm" | "least_common_multiple" => Self::Lcm,
            "sign" => Self::Sign,
            "signbit" => Self::SignBit,
            "decimal_division" => Self::DecimalDivision,
            "floor" => Self::Floor,
            "ceil" | "ceiling" => Self::Ceil,
            "trunc" => Self::Round(Mode::Trunc),
            "round" => Self::Round(Mode::Away),
            "round_even" | "roundbankers" => Self::Round(Mode::Even),
            "even" => Self::Even,
            "pow" | "power" => Self::Pow,
            "sqrt" => Self::Sqrt,
            "cbrt" => Self::Cbrt,
            "exp" => Self::Exp,
            "sin" => Self::Sin,
            "cos" => Self::Cos,
            "tan" => Self::Tan,
            "atan" => Self::Atan,
            "atan2" => Self::Atan2,
            _ => return None,
        })
    }

    pub fn binary(self) -> bool {
        matches!(
            self,
            Self::Binom
                | Self::Gcd
                | Self::Lcm
                | Self::Pow
                | Self::Atan2
                | Self::DecimalDivision
                | Self::Round(Mode::Even)
        )
    }

    pub fn bind(self, args: &[Expr], columns: &[Type]) -> Result<Type> {
        if let Self::Round(mode) = self {
            return mode.bind(args, columns);
        }
        if matches!(self, Self::DecimalDivision) {
            let scale = match args.get(2) {
                None => None,
                Some(Expr::Literal(Value::Int(n))) if *n >= 0 => Some(*n as u32),
                _ => {
                    return Err(
                        "decimal_division scale must be a nonnegative integer literal".into(),
                    );
                }
            };
            return args[0]
                .ty(columns)
                .division_type(args[1].ty(columns), scale);
        }
        let mut ty = Type::Null;
        for arg in args {
            let t = arg.ty(columns);
            if t == Type::Null {
                continue;
            }
            let valid = match self {
                Self::Binom | Self::Factorial => t.integer() && t.common(Type::Int) == Type::Int,
                Self::BitCount | Self::Gcd | Self::Lcm => t.integer() && t != Type::UHugeInt,
                _ => t.integer() || matches!(t, Type::Float | Type::Double | Type::Decimal(..)),
            };
            if !valid {
                return Err(format!("invalid argument to {self:?}").into());
            }
            ty = ty.common(t);
        }
        Ok(match self {
            Self::BitCount if matches!(ty, Type::HugeInt | Type::UBigInt) => Type::SmallInt,
            Self::SignBit => Type::Bool,
            Self::BitCount | Self::Sign => Type::TinyInt,
            Self::Gcd | Self::Lcm => ty.common(Type::BigInt),
            Self::Binom | Self::Factorial => Type::HugeInt,
            Self::Floor | Self::Ceil if matches!(ty, Type::Decimal(..)) => {
                let Type::Decimal(w, _) = ty else {
                    unreachable!()
                };
                Type::Decimal(w, 0)
            }
            Self::Floor | Self::Ceil if ty.integer() => Type::Double,
            Self::Floor | Self::Ceil | Self::Positive => ty,
            _ => Type::Double,
        })
    }

    pub fn eval(self, args: &[Expr], ty: Type, row: &[Value]) -> Result<Value> {
        let x = args[0].eval(row)?;
        if x == Value::Null {
            return Ok(Value::Null);
        }
        if let Value::Decimal(d) = &x {
            match self {
                Self::Floor | Self::Ceil => return Ok(d.integral(self)),
                Self::Sign => {
                    return Ok(Value::TinyInt(match d.coefficient.sign() {
                        num_bigint::Sign::Minus => -1,
                        num_bigint::Sign::NoSign => 0,
                        num_bigint::Sign::Plus => 1,
                    }));
                }
                _ => {}
            }
        }
        let y = if args.len() >= 2 {
            let y = args[1].eval(row)?;
            if y == Value::Null {
                return Ok(Value::Null);
            }
            y
        } else {
            Value::Null
        };
        let integer = |v: &Value| v.integer().ok_or("expected integer");
        Ok(match self {
            Self::Positive => x.cast(ty)?,
            Self::SignBit => Value::Bool(x.real()?.is_sign_negative()),
            Self::DecimalDivision => super::Decimal::divide(x, y, ty)?,
            Self::BitCount => {
                let bits = match x {
                    Value::TinyInt(n) => n.count_ones(),
                    Value::SmallInt(n) => n.count_ones(),
                    Value::Int(n) => n.count_ones(),
                    Value::BigInt(n) => n.count_ones(),
                    Value::HugeInt(n) => n.count_ones(),
                    Value::UTinyInt(n) => n.count_ones(),
                    Value::USmallInt(n) => n.count_ones(),
                    Value::UInt(n) => n.count_ones(),
                    Value::UBigInt(n) => n.count_ones(),
                    _ => return Err("expected integer".into()),
                };
                Value::Int(bits as i32).cast(ty)?
            }
            Self::Factorial => {
                let n = integer(&x)?;
                if n < 0 {
                    return Err(Error::Range("factorial of a negative number is undefined"));
                }
                Value::HugeInt(
                    (2..=n)
                        .try_fold(1i128, i128::checked_mul)
                        .ok_or(Error::Range("Value out of range"))?,
                )
            }
            Self::Binom => Value::HugeInt(binom(integer(&x)?, integer(&y)?)?),
            Self::Gcd | Self::Lcm => {
                let (a, b) = (integer(&x)?, integer(&y)?);
                if matches!(self, Self::Lcm) && (a == 0 || b == 0) {
                    return Value::Int(0).cast(ty);
                }
                let d = gcd(a.unsigned_abs(), b.unsigned_abs());
                let (min, max) = if ty == Type::BigInt {
                    (i128::from(i64::MIN), i128::from(i64::MAX))
                } else {
                    (i128::MIN, i128::MAX)
                };
                if d > max as u128 {
                    return Err(Error::Overflow(format!("Overflow on abs({min})")));
                }
                let result = if matches!(self, Self::Lcm) {
                    a.checked_mul(b / d as i128)
                        .filter(|n| (min..=max).contains(n))
                        .ok_or(Error::Range("lcm value is out of range"))?
                } else {
                    d as i128
                };
                Value::HugeInt(result).cast(ty)?.unary(true)?
            }
            Self::Sign => {
                let n = x.real()?;
                Value::TinyInt(if n == 0.0 || n.is_nan() {
                    0
                } else if n > 0.0 {
                    1
                } else {
                    -1
                })
            }
            Self::Round(mode) => mode.eval(x, y, ty)?,
            Self::Floor => Value::Real(x.real()?.floor()).cast(ty)?,
            Self::Ceil => Value::Real(x.real()?.ceil()).cast(ty)?,
            Self::Even => {
                let n = x.real()?;
                Value::Real(((n.abs().ceil() / 2.).ceil() * 2.).copysign(n))
            }
            Self::Pow => Value::Real(x.real()?.powf(y.real()?)),
            Self::Sqrt => Value::Real(x.real()?.sqrt()),
            Self::Cbrt => Value::Real(x.real()?.cbrt()),
            Self::Exp => Value::Real(x.real()?.exp()),
            Self::Sin => Value::Real(x.real()?.sin()),
            Self::Cos => Value::Real(x.real()?.cos()),
            Self::Tan => Value::Real(x.real()?.tan()),
            Self::Atan => Value::Real(x.real()?.atan()),
            Self::Atan2 => Value::Real(x.real()?.atan2(y.real()?)),
        })
    }
}

fn gcd(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn binom(n: i128, k: i128) -> Result<i128> {
    if n < 0 || k < 0 {
        return Err(Error::Range("binom with negative input is undefined"));
    }
    if k > n {
        return Ok(0);
    }
    let mut result = 1i128;
    for i in 1..=k.min(n - k) {
        // Cancel the denominator first so a representable coefficient never overflows.
        let numerator = n - i + 1;
        let d = gcd(numerator as u128, i as u128) as i128;
        result = (result / (i / d))
            .checked_mul(numerator / d)
            .ok_or(Error::Range("Value out of range"))?;
    }
    Ok(result)
}

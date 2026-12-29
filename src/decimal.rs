use super::{Error, NumericFn, Parser, Result, Token, Type, Value};
use num_bigint::BigInt;
use num_traits::{FromPrimitive, Signed, ToPrimitive, Zero};
use std::fmt;

// Bound both declared precision and powers of ten derived from untrusted SQL.
const MAX_WIDTH: u32 = 65_535;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Decimal {
    pub(crate) coefficient: BigInt,
    pub(crate) width: u32,
    pub(crate) scale: u32,
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.scale == 0 {
            return self.coefficient.fmt(f);
        }
        if self.coefficient.is_negative() {
            f.write_str("-")?;
        }
        let digits = self.coefficient.magnitude().to_string();
        let scale = self.scale as usize;
        if digits.len() <= scale {
            write!(f, "0.{digits:0>scale$}")
        } else {
            let (whole, fraction) = digits.split_at(digits.len() - scale);
            write!(f, "{whole}.{fraction}")
        }
    }
}

impl Parser {
    fn decimal_parameter(&mut self) -> Result<u32> {
        if let Some(Token::Number(s, false)) = self.tokens.next() {
            return s.parse().map_err(|_| "invalid decimal parameter".into());
        }
        Err("expected decimal parameter".into())
    }

    pub(super) fn decimal_type(&mut self) -> Result<Type> {
        if !self.eat(Token::LParen) || self.eat(Token::RParen) {
            return Ok(Type::Decimal(18, 3));
        }
        let w = self.decimal_parameter()?;
        let s = if self.eat(Token::Comma) {
            self.decimal_parameter()?
        } else {
            0
        };
        self.expect(Token::RParen)?;
        if w == 0 || w > MAX_WIDTH || s > w {
            return Err("invalid or unsupported decimal width or scale".into());
        }
        Ok(Type::Decimal(w, s))
    }
}

impl Type {
    fn precision(self) -> Option<(u32, u32)> {
        use Type::*;
        Some(match self {
            Decimal(w, s) => (w, s),
            TinyInt | UTinyInt => (3, 0),
            SmallInt | USmallInt => (5, 0),
            Int | UInt => (10, 0),
            BigInt => (19, 0),
            UBigInt => (20, 0),
            HugeInt | UHugeInt => (38, 0),
            Null => (0, 0),
            _ => return None,
        })
    }

    pub(crate) fn decimal_sum(width: u32, scale: u32) -> Result<Self> {
        let width = if width <= 38 { 38 } else { width + 20 };
        if width > MAX_WIDTH {
            return Err("unsupported decimal sum width".into());
        }
        Ok(Self::Decimal(width, scale))
    }

    pub(crate) fn division_type(self, rhs: Self, scale: Option<u32>) -> Result<Self> {
        let (Some((a, x)), Some((b, y))) = (self.precision(), rhs.precision()) else {
            return Err("decimal_division requires exact numeric arguments".into());
        };
        let s = scale.unwrap_or(6.max(x + b + 1));
        if s > MAX_WIDTH || a - x + y + s > MAX_WIDTH || a - x + y + s == 0 {
            return Err("unsupported decimal_division width or scale".into());
        }
        Ok(Self::Decimal(a - x + y + s, s))
    }

    pub(crate) fn decimal_result(self, rhs: Self, op: Option<&Token>) -> Self {
        use Token::*;
        if matches!(op, Some(Div | DuckIntDiv))
            || matches!(self, Self::Float | Self::Double)
            || matches!(rhs, Self::Float | Self::Double)
        {
            return Self::Double;
        }
        let (Some((a, x)), Some((b, y))) = (self.precision(), rhs.precision()) else {
            return Self::Mixed;
        };
        let scale = x.max(y);
        let (w, s) = match op {
            // DuckDB keeps small products in checked INT64 storage.
            Some(Mul) if a.max(b) <= 18 && a + b > 18 && x + y < 18 => (18, x + y),
            Some(Mul) => (a + b, x + y),
            _ => (
                (a - x).max(b - y) + scale + u32::from(matches!(op, Some(Plus | Minus))),
                scale,
            ),
        };
        if w > MAX_WIDTH {
            Self::Mixed
        } else {
            Self::Decimal(w, s)
        }
    }
}

fn factor(power: u32) -> BigInt {
    BigInt::from(10).pow(power)
}

// Shift the decimal point before rounding. Never allocate a power based on
// an unchecked exponent, even for inputs like '1e999999999'.
fn parse(input: &str, width: u32, scale: u32) -> Option<BigInt> {
    let input = input.trim();
    let unsigned = input.strip_prefix(['+', '-']).unwrap_or(input);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().ok()?),
        None => (unsigned, 0),
    };
    let (whole, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() && frac.is_empty()
        || !whole
            .bytes()
            .chain(frac.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let digits = [whole, frac].concat();
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(BigInt::ZERO);
    }
    let cut = digits.len() as i64 - frac.len() as i64 + i64::from(exponent) + i64::from(scale);
    if cut < 0 {
        return Some(BigInt::ZERO);
    }
    if cut > i64::from(width) {
        return None;
    }
    let cut = cut as usize;
    let mut n = if cut == 0 {
        BigInt::ZERO
    } else {
        digits[..cut.min(digits.len())].parse().ok()?
    };
    if cut > digits.len() {
        n *= factor((cut - digits.len()) as u32);
    } else if digits.as_bytes().get(cut).is_some_and(|&b| b >= b'5') {
        n += 1;
    }
    Some(if input.starts_with('-') { -n } else { n })
}

fn divide_even(numerator: BigInt, denominator: BigInt) -> BigInt {
    let mut quotient = &numerator / &denominator;
    let twice_remainder = (&numerator % &denominator) * 2u8;
    if twice_remainder > denominator || (twice_remainder == denominator && quotient.bit(0)) {
        quotient += 1;
    }
    quotient
}

// The pinned Linux build uses long double intermediates (64 significant bits).
// Keep these integers nonnegative so ties round symmetrically for either sign.
fn extended_integer(n: BigInt) -> BigInt {
    let shift = n.bits().saturating_sub(64);
    if shift == 0 {
        n
    } else {
        divide_even(n, BigInt::from(1) << shift) << shift
    }
}

fn extended_average(sum: &BigInt, divisor: BigInt) -> f64 {
    // Above signed HUGEINT, DuckDB builds the magnitude byte by byte.
    // The ninth byte forces rounding to 64 bits. After that each new byte
    // is below half an ulp, so the remaining bytes only shift the result.
    let mut n = if sum.bits() > 127 {
        let shift = (sum.bits().div_ceil(8) - 9) * 8;
        extended_integer(sum.abs() >> shift) << shift
    } else {
        extended_integer(sum.abs())
    };
    let mut d = extended_integer(divisor);
    let mut shift = 64 + d.bits() as i32 - n.bits() as i32;
    if shift >= 0 {
        n <<= shift;
    } else {
        d <<= -shift;
    }
    // Normalize the quotient to [2^63, 2^64) before rounding.
    if n >= &d << 64 {
        d <<= 1;
        shift -= 1;
    }
    let mantissa = divide_even(n, d).to_f64().unwrap();
    let result = (mantissa / 2f64.powi(63)) * 2f64.powi(63 - shift);
    if sum.is_negative() { -result } else { result }
}

impl Decimal {
    pub(crate) fn average(&self, count: usize) -> Result<f64> {
        if self.coefficient.is_zero() {
            return Ok(0.0);
        }
        if self.scale <= f64::MAX_10_EXP as u32 {
            let scale = factor(self.scale).to_f64().unwrap();
            if self.width <= 4 {
                return Ok(self.coefficient.to_f64().unwrap() / (scale * count as f64));
            }
            let divisor = BigInt::from_f64(scale).unwrap() * count;
            let value = extended_average(&self.coefficient, divisor);
            if value.is_normal() {
                return Ok(value);
            }
        }
        // Beyond the floating-point range, as in DuckDB's
        // wide decimal AVG, retain guard digits and a sticky remainder digit.
        let extra = 40 + count.ilog10() + 1;
        let scaled = &self.coefficient * factor(extra);
        let quotient = &scaled / count;
        let sticky = u8::from(!(scaled % count).is_zero());
        let scale = self.scale + extra + 1;
        format!("{quotient}{sticky}e-{scale}")
            .parse::<f64>()
            .ok()
            .filter(|x| x.is_finite())
            .ok_or_else(|| Error::DecimalConversion("Decimal average out of DOUBLE range".into()))
    }

    fn value(coefficient: BigInt, width: u32, scale: u32) -> Value {
        Value::Decimal(Box::new(Self {
            coefficient,
            width,
            scale,
        }))
    }

    pub(crate) fn literal(text: &str) -> Result<Value> {
        let unsigned = text.trim_start_matches('-');
        let width = unsigned.len() - 1;
        if width > MAX_WIDTH as usize {
            return Err("decimal literal too large".into());
        }
        let scale = unsigned.split_once('.').unwrap().1.len() as u32;
        let coefficient = parse(text, width as u32, scale).ok_or("invalid decimal")?;
        Ok(Self::value(coefficient, width as u32, scale))
    }

    pub(crate) fn convert(v: &Value, w: u32, s: u32) -> Result<Value> {
        let n = match v {
            Value::Decimal(d) => Some(d.rescale(s)),
            Value::Text(text) => parse(text, w, s),
            Value::Bool(b) => Some(BigInt::from(*b) * factor(s)),
            Value::Float(_) | Value::Real(_) if w <= 38 => {
                let rounded = (v.real()? * 10f64.powi(s as i32)).round();
                if rounded.abs() < 10f64.powi(w as i32) {
                    return Ok(Self::value(BigInt::from_f64(rounded).unwrap(), w, s));
                }
                None
            }
            Value::Float(_) | Value::Real(_) => parse(&v.to_string(), w, s),
            _ => Some(v.exact_integer().ok_or("expected number")?.as_ref() * factor(s)),
        };
        if let Some(n) = n
            && n.magnitude().to_str_radix(10).len() <= w as usize
        {
            return Ok(Self::value(n, w, s));
        }
        let target = format!("DECIMAL({w},{s})");
        Err(Error::DecimalConversion(match v {
            Value::Text(_) => format!("Could not convert string \"{v}\" to {target}"),
            Value::Decimal(_) => {
                format!("Casting value \"{v}\" to type {target} failed: value is out of range!")
            }
            _ => format!("Could not cast value {v} to {target}"),
        }))
    }

    pub(crate) fn rescale(&self, scale: u32) -> BigInt {
        if scale == self.scale {
            return self.coefficient.clone();
        }
        if scale >= self.scale {
            return &self.coefficient * factor(scale - self.scale);
        }
        let div = factor(self.scale - scale);
        let half = &div / 2;
        (&self.coefficient + self.coefficient.signum() * half) / div
    }

    pub(crate) fn integral(&self, op: NumericFn) -> Value {
        let div = factor(self.scale);
        let mut n = &self.coefficient / &div;
        if !(&self.coefficient % div).is_zero() {
            match op {
                NumericFn::Floor if self.coefficient.is_negative() => n -= 1,
                NumericFn::Ceil if self.coefficient.is_positive() => n += 1,
                _ => {}
            }
        }
        Self::value(n, self.width, 0)
    }

    pub(crate) fn divide(a: Value, b: Value, ty: Type) -> Result<Value> {
        let Type::Decimal(w, s) = ty else {
            return Err("expected decimal result".into());
        };
        let operand = |v: Value| -> Result<Box<Decimal>> {
            let (w, s) = v.ty().precision().ok_or("expected decimal operand")?;
            let Value::Decimal(d) = v.cast(Type::Decimal(w, s))? else {
                return Err("expected decimal".into());
            };
            Ok(d)
        };
        let (a, b) = (operand(a)?, operand(b)?);
        if b.coefficient.is_zero() {
            return Err(Error::DecimalDivisionByZero);
        }
        let negative = a.coefficient.sign() != b.coefficient.sign();
        let mut numerator = a.coefficient.abs();
        let mut denominator = b.coefficient.abs();
        if s + b.scale >= a.scale {
            numerator *= factor(s + b.scale - a.scale);
        } else {
            denominator *= factor(a.scale - s - b.scale);
        }
        // Unlike a cast, decimal_division breaks ties toward an even quotient.
        let quotient = divide_even(numerator, denominator);
        if quotient.magnitude().to_str_radix(10).len() > w as usize {
            return Err(Error::Range(
                "decimal_division: result out of range for result type",
            ));
        }
        Ok(Self::value(
            if negative { -quotient } else { quotient },
            w,
            s,
        ))
    }

    pub(crate) fn binary(a: &Value, op: &Token, b: &Value, w: u32, s: u32) -> Result<Value> {
        let n = if *op == Token::Mul {
            a.coefficient()? * b.coefficient()?
        } else {
            let (a, b) = (a.scaled(s)?, b.scaled(s)?);
            match op {
                Token::Plus => a + b,
                Token::Minus => a - b,
                Token::Mod if b.is_zero() => return Err(Error::DivisionByZero),
                Token::Mod => a % b,
                _ => return Err("unsupported decimal operator".into()),
            }
        };
        if n.magnitude().to_str_radix(10).len() > w as usize {
            return Err(Error::Range(if *op == Token::Mul {
                "Overflow in multiplication of DECIMAL"
            } else {
                "Overflow in DECIMAL arithmetic"
            }));
        }
        Ok(Self::value(n, w, s))
    }
}

impl Value {
    fn coefficient(&self) -> Result<BigInt> {
        match self {
            Self::Decimal(d) => Ok(d.coefficient.clone()),
            _ => Ok(self.exact_integer().ok_or("expected number")?.into_owned()),
        }
    }
    pub(crate) fn scaled(&self, s: u32) -> Result<BigInt> {
        match self {
            Self::Decimal(d) => Ok(d.rescale(s)),
            _ => Ok(self.exact_integer().ok_or("expected number")?.as_ref() * factor(s)),
        }
    }
}

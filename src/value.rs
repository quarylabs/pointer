use super::{Result, Token};
use std::fmt;
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Type {
    Null,
    Mixed,
    Bool,
    Int,
    BigInt,
    Float,
    Double,
    Text,
}
impl Type {
    pub fn common(self, other: Self) -> Self {
        match (self, other) {
            (Self::Null, t) | (t, Self::Null) => t,
            (Self::Int, Self::BigInt) | (Self::BigInt, Self::Int) => Self::BigInt,
            (a, b) if a == b => a,
            (
                Self::Int | Self::BigInt | Self::Float | Self::Double,
                Self::Int | Self::BigInt | Self::Float | Self::Double,
            ) => Self::Double,
            _ => Self::Mixed,
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "integer" | "int" => Ok(Self::Int),
            "bool" | "boolean" => Ok(Self::Bool),
            "real" | "float" => Ok(Self::Float),
            "double" => Ok(Self::Double),
            "varchar" | "text" => Ok(Self::Text),
            _ => Err(format!("unsupported type {s}")),
        }
    }
}
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Bool(bool),
    Null,
    Int(i32),
    BigInt(i64),
    Float(f32),
    Real(f64),
    Text(String),
}
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Bool(b) => write!(f, "{b}"),
            Self::Null => write!(f, "NULL"),
            Self::BigInt(n) => write!(f, "{n}"),
            Self::Int(n) => write!(f, "{n}"),
            Self::Float(n) => write!(f, "{n:?}"),
            Self::Real(n) => write!(f, "{n:?}"),
            Self::Text(s) => write!(f, "{s}"),
        }
    }
}
impl Value {
    pub(crate) fn ty(&self) -> Type {
        match self {
            Self::Null => Type::Null,
            Self::Bool(_) => Type::Bool,
            Self::Int(_) => Type::Int,
            Self::BigInt(_) => Type::BigInt,
            Self::Float(_) => Type::Float,
            Self::Real(_) => Type::Double,
            Self::Text(_) => Type::Text,
        }
    }
    pub(crate) fn number(n: &str) -> Result<Self> {
        if n.contains(['.', 'e', 'E']) {
            n.parse().map(Self::Real).map_err(|_| "invalid real".into())
        } else {
            n.parse()
                .map(Self::Int)
                .map_err(|_| "invalid or out of range integer".into())
        }
    }
    pub(crate) fn real(&self) -> Result<f64> {
        match self {
            Self::Int(n) => Ok((*n).into()),
            Self::BigInt(n) => Ok(*n as f64),
            Self::Float(n) => Ok((*n).into()),
            Self::Real(n) => Ok(*n),
            _ => Err("expected number".into()),
        }
    }
    pub(crate) fn cast(self, t: Type) -> Result<Self> {
        if self == Self::Null || self.ty() == t {
            return Ok(self);
        }
        if t == Type::Text {
            return Ok(Self::Text(self.to_string()));
        }
        if let (Type::BigInt, Self::Text(s)) = (t, &self) {
            return parse_bigint(s.trim()).map(Self::BigInt);
        }
        let n = match &self {
            Self::Text(s) => s
                .trim()
                .parse::<f64>()
                .map_err(|_| "invalid numeric cast")?,
            _ => self.real()?,
        };
        let rounded = if matches!(self, Self::Text(_)) {
            n.round()
        } else {
            n.round_ties_even()
        };
        match t {
            Type::BigInt if (i64::MIN as f64..-(i64::MIN as f64)).contains(&rounded) => {
                Ok(Self::BigInt(rounded as i64))
            }
            Type::Int if (i32::MIN as f64..=i32::MAX as f64).contains(&rounded) => {
                Ok(Self::Int(rounded as i32))
            }
            Type::Float if n.is_finite() && !(n as f32).is_finite() => {
                Err("float out of range".into())
            }
            Type::Float => Ok(Self::Float(n as f32)),
            Type::Double => Ok(Self::Real(n)),
            _ => Err("integer out of range".into()),
        }
    }
    pub(crate) fn unary(self, abs: bool) -> Result<Self> {
        match self {
            Self::Null => Ok(self),
            Self::Float(n) => Ok(Self::Float(if abs { n.abs() } else { -n })),
            Self::BigInt(n) => if abs {
                n.checked_abs()
            } else {
                n.checked_neg()
            }
            .map(Self::BigInt)
            .ok_or("integer overflow".into()),
            Self::Int(n) => if abs {
                n.checked_abs()
            } else {
                n.checked_neg()
            }
            .map(Self::Int)
            .ok_or("integer overflow".into()),
            _ => {
                let n = self.real()?;
                Ok(Self::Real(if abs { n.abs() } else { -n }))
            }
        }
    }
    fn integer(&self) -> Option<i64> {
        match self {
            Self::Int(n) => Some(i64::from(*n)),
            Self::BigInt(n) => Some(*n),
            _ => None,
        }
    }
    pub(crate) fn compare(&self, other: &Self) -> Result<std::cmp::Ordering> {
        if let (Some(x), Some(y)) = (self.integer(), other.integer()) {
            return Ok(x.cmp(&y));
        }
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => Ok(a.cmp(b)),
            (Self::Bool(a), Self::Bool(b)) => Ok(a.cmp(b)),
            _ => {
                let (a, b) = (self.real()?, other.real()?);
                // DuckDB treats all NaNs as equal and greater than +infinity.
                Ok(a.partial_cmp(&b)
                    .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan())))
            }
        }
    }
    pub(crate) fn binary(self, op: &Token, r: Self) -> Result<Self> {
        use Token::*;
        if self == Self::Null || r == Self::Null {
            return Ok(Self::Null);
        }
        if matches!(op, Eq | Neq | Gt | Lt | GtEq | LtEq) {
            let ord = self.compare(&r)?;
            return Ok(Self::Bool(match op {
                Eq => ord.is_eq(),
                Neq => ord.is_ne(),
                Gt => ord.is_gt(),
                Lt => ord.is_lt(),
                GtEq => ord.is_ge(),
                LtEq => ord.is_le(),
                _ => unreachable!(),
            }));
        }
        if let (Some(a), Some(b)) = (self.integer(), r.integer())
            && *op != Div
        {
            let result = match op {
                Plus => a.checked_add(b),
                Minus => a.checked_sub(b),
                Mul => a.checked_mul(b),
                Mod if b == 0 => return Ok(Self::Null),
                Mod => Some(a.wrapping_rem(b)),
                DuckIntDiv if b == 0 => return Err("Division by zero".into()),
                DuckIntDiv => a.checked_div(b),
                _ => unreachable!(),
            }
            .ok_or("integer overflow")?;
            return if matches!((&self, &r), (Self::Int(_), Self::Int(_))) {
                Ok(Self::Int(
                    result.try_into().map_err(|_| "integer overflow")?,
                ))
            } else {
                Ok(Self::BigInt(result))
            };
        }
        if let (Self::Float(a), Self::Float(b)) = (&self, &r) {
            return Ok(Self::Float(match op {
                Plus => a + b,
                Minus => a - b,
                Mul => a * b,
                Mod if *b == 0. => return Ok(Self::Null),
                Mod => a % b,
                DuckIntDiv if *b == 0. => return Err("Division by zero".into()),
                Div | DuckIntDiv => a / b,
                _ => unreachable!(),
            }));
        }
        let (a, b) = (self.real()?, r.real()?);
        Ok(Self::Real(match op {
            Plus => a + b,
            Minus => a - b,
            Mul => a * b,
            Mod if b == 0. => return Ok(Self::Null),
            Mod => a % b,
            Div => a / b,
            DuckIntDiv if b == 0. => return Err("Division by zero".into()),
            DuckIntDiv => a / b,
            _ => unreachable!(),
        }))
    }
}

// Round decimal text half away from zero, without losing digits through f64.
fn parse_bigint(text: &str) -> Result<i64> {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().map_err(|_| "invalid numeric cast")?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = whole.bytes().chain(fraction.bytes());
    if mantissa.is_empty() || mantissa == "." || !digits.clone().all(|d| d.is_ascii_digit()) {
        return Err("invalid numeric cast".into());
    }
    let point = whole.len() as i64 + i64::from(exponent);
    if point < 0 {
        return Ok(0);
    }
    let mut value = 0i128;
    for digit in digits.by_ref().take(point as usize) {
        value = value * 10 + i128::from(digit - b'0');
        if value > -(i64::MIN as i128) {
            return Err("integer out of range".into());
        }
    }
    let padding = point - (whole.len() + fraction.len()) as i64;
    if padding > 0 && value != 0 {
        if padding > 18 {
            return Err("integer out of range".into());
        }
        value *= 10i128.pow(padding as u32);
    }
    if digits.next().is_some_and(|d| d >= b'5') {
        value += 1;
    }
    if text.starts_with('-') {
        value = -value;
    }
    value.try_into().map_err(|_| "integer out of range".into())
}

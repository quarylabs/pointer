use super::{Result, Token};
use std::fmt;
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) enum Type {
    Null,
    Mixed,
    Bool,
    // Signed types are ordered by width for common type inference.
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    HugeInt,
    Float,
    Double,
    Text,
    TextList,
    Json,
    List,
    Struct,
    Map,
}
impl Type {
    pub fn integer(self) -> bool {
        matches!(
            self,
            Self::TinyInt | Self::SmallInt | Self::Int | Self::BigInt | Self::HugeInt
        )
    }
    pub fn common(self, other: Self) -> Self {
        match (self, other) {
            (Self::Null, t) | (t, Self::Null) => t,
            (a, b) if a == b => a,
            (a, b) if a.integer() && b.integer() => a.max(b),
            (a, b)
                if (a.integer() || matches!(a, Self::Float | Self::Double))
                    && (b.integer() || matches!(b, Self::Float | Self::Double)) =>
            {
                Self::Double
            }
            _ => Self::Mixed,
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "tinyint" | "int1" => Ok(Self::TinyInt),
            "smallint" | "int2" | "int16" | "short" => Ok(Self::SmallInt),
            "integer" | "int" | "int4" | "int32" => Ok(Self::Int),
            "bigint" | "int8" | "int64" | "long" => Ok(Self::BigInt),
            "hugeint" | "int128" => Ok(Self::HugeInt),
            "bool" | "boolean" => Ok(Self::Bool),
            "real" | "float" => Ok(Self::Float),
            "double" => Ok(Self::Double),
            "json" => Ok(Self::Json),
            "varchar" | "text" | "string" => Ok(Self::Text),
            _ => Err(format!("unsupported type {s}")),
        }
    }
}
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Value {
    Bool(bool),
    Null,
    TinyInt(i8),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    HugeInt(i128),
    Float(f32),
    Real(f64),
    Text(String),
    TextList(Vec<Option<String>>),
    Json(String),
    List(Vec<Value>),
    Struct(Vec<(String, Value)>),
    Map(Vec<(String, Value)>),
}
fn nested_string(f: &mut fmt::Formatter<'_>, text: &str, quote: bool) -> fmt::Result {
    if quote
        || text.is_empty()
        || text.eq_ignore_ascii_case("null")
        || text.trim() != text
        || text.contains([',', '[', ']', '{', '}', ':', '=', '\'', '"', '\\'])
    {
        write!(f, "'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    } else {
        f.write_str(text)
    }
}

impl Value {
    fn nested(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(s) => nested_string(f, s, false),
            _ => fmt::Display::fmt(self, f),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Bool(b) => write!(f, "{b}"),
            Self::Null => write!(f, "NULL"),
            Self::TinyInt(n) => write!(f, "{n}"),
            Self::SmallInt(n) => write!(f, "{n}"),
            Self::Int(n) => write!(f, "{n}"),
            Self::BigInt(n) => write!(f, "{n}"),
            Self::HugeInt(n) => write!(f, "{n}"),
            Self::Float(n) => write!(f, "{n:?}"),
            Self::Real(n) => write!(f, "{n:?}"),
            Self::Text(s) | Self::Json(s) => write!(f, "{s}"),
            Self::List(items) => {
                f.write_str("[")?;
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    v.nested(f)?;
                }
                f.write_str("]")
            }
            Self::Struct(fields) | Self::Map(fields) => {
                f.write_str("{")?;
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    let record = matches!(self, Self::Struct(_));
                    nested_string(f, k, record)?;
                    f.write_str(if record { ": " } else { "=" })?;
                    v.nested(f)?;
                }
                f.write_str("}")
            }
            Self::TextList(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    match item {
                        None => write!(f, "NULL")?,
                        Some(s)
                            if s.is_empty()
                                || s.eq_ignore_ascii_case("NULL")
                                || s.trim() != s
                                || s.contains([',', '[', ']', '\'', '"', '\\']) =>
                        {
                            write!(f, "'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))?
                        }
                        Some(s) => write!(f, "{s}")?,
                    }
                }
                write!(f, "]")
            }
        }
    }
}
impl Value {
    pub(crate) fn ty(&self) -> Type {
        match self {
            Self::Null => Type::Null,
            Self::Bool(_) => Type::Bool,
            Self::TinyInt(_) => Type::TinyInt,
            Self::SmallInt(_) => Type::SmallInt,
            Self::Int(_) => Type::Int,
            Self::BigInt(_) => Type::BigInt,
            Self::HugeInt(_) => Type::HugeInt,
            Self::Float(_) => Type::Float,
            Self::Real(_) => Type::Double,
            Self::Text(_) => Type::Text,
            Self::Json(_) => Type::Json,
            Self::List(_) => Type::List,
            Self::Struct(_) => Type::Struct,
            Self::Map(_) => Type::Map,
            Self::TextList(_) => Type::TextList,
        }
    }
    pub(crate) fn number(n: &str) -> Result<Self> {
        if n.contains(['.', 'e', 'E']) {
            n.parse().map(Self::Real).map_err(|_| "invalid real".into())
        } else {
            n.parse()
                .map(Self::Int)
                .or_else(|_| n.parse().map(Self::BigInt))
                .or_else(|_| n.parse().map(Self::HugeInt))
                .map_err(|_| "invalid or out of range integer".into())
        }
    }
    pub(crate) fn implicit_int(&self) -> Option<i32> {
        match self {
            Self::TinyInt(n) => Some((*n).into()),
            Self::SmallInt(n) => Some((*n).into()),
            Self::Int(n) => Some(*n),
            _ => None,
        }
    }
    pub(crate) fn integer(&self) -> Option<i128> {
        match self {
            Self::TinyInt(n) => Some((*n).into()),
            Self::SmallInt(n) => Some((*n).into()),
            Self::Int(n) => Some((*n).into()),
            Self::BigInt(n) => Some((*n).into()),
            Self::HugeInt(n) => Some(*n),
            _ => None,
        }
    }
    fn from_integer(n: i128, t: Type) -> Option<Self> {
        match t {
            Type::TinyInt => i8::try_from(n).ok().map(Self::TinyInt),
            Type::SmallInt => i16::try_from(n).ok().map(Self::SmallInt),
            Type::Int => i32::try_from(n).ok().map(Self::Int),
            Type::BigInt => i64::try_from(n).ok().map(Self::BigInt),
            Type::HugeInt => Some(Self::HugeInt(n)),
            _ => None,
        }
    }
    pub(crate) fn real(&self) -> Result<f64> {
        match self {
            Self::TinyInt(n) => Ok((*n).into()),
            Self::SmallInt(n) => Ok((*n).into()),
            Self::Int(n) => Ok((*n).into()),
            Self::BigInt(n) => Ok(*n as f64),
            Self::HugeInt(n) => Ok(*n as f64),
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
        if t == Type::Json || matches!(self, Self::Json(_)) {
            return super::json::cast(self, t);
        }
        if t.integer() {
            if let Some(n) = self.integer() {
                return Self::from_integer(n, t).ok_or_else(|| "integer out of range".into());
            }
            if let Self::Text(s) = &self {
                let n = parse_integer(s.trim())?;
                return Self::from_integer(n, t).ok_or_else(|| "integer out of range".into());
            }
        }
        let n = match &self {
            Self::Text(s) => s
                .trim()
                .parse::<f64>()
                .map_err(|_| "invalid numeric cast")?,
            _ => self.real()?,
        };
        let rounded = n.round_ties_even();
        match t {
            _ if t.integer() && (i128::MIN as f64..-(i128::MIN as f64)).contains(&rounded) => {
                Self::from_integer(rounded as i128, t).ok_or_else(|| "integer out of range".into())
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
        if let Some(n) = self.integer() {
            return if abs {
                n.checked_abs()
            } else {
                n.checked_neg()
            }
            .and_then(|n| Self::from_integer(n, self.ty()))
            .ok_or_else(|| "integer overflow".into());
        }
        match self {
            Self::Null => Ok(self),
            Self::Float(n) => Ok(Self::Float(if abs { n.abs() } else { -n })),
            _ => {
                let n = self.real()?;
                Ok(Self::Real(if abs { n.abs() } else { -n }))
            }
        }
    }
    pub(crate) fn compare(&self, other: &Self) -> Result<std::cmp::Ordering> {
        if let (Some(a), Some(b)) = (self.integer(), other.integer()) {
            return Ok(a.cmp(&b));
        }
        match (self, other) {
            (Self::Json(a), Self::Json(b)) | (Self::Text(a), Self::Text(b)) => Ok(a.cmp(b)),
            (Self::Json(a), Self::Text(b)) | (Self::Text(a), Self::Json(b)) => {
                let text = if matches!(self, Self::Text(_)) { a } else { b };
                Self::Text(text.clone()).cast(Type::Json)?;
                Ok(a.cmp(b))
            }
            (Self::Bool(a), Self::Bool(b)) => Ok(a.cmp(b)),
            _ => {
                let (a, b) = (self.real()?, other.real()?);
                // DuckDB treats all NaNs as equal and greater than +infinity.
                Ok(a.partial_cmp(&b)
                    .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan())))
            }
        }
    }
    pub(crate) fn binary(&self, op: &Token, r: &Self) -> Result<Self> {
        use Token::*;
        if matches!(self, Self::Null) || matches!(r, Self::Null) {
            return Ok(Self::Null);
        }
        if matches!(op, Eq | Neq | Gt | Lt | GtEq | LtEq) {
            let ord = self.compare(r)?;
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
            return match op {
                Plus => a.checked_add(b),
                Minus => a.checked_sub(b),
                Mul => a.checked_mul(b),
                Mod if b == 0 => return Ok(Self::Null),
                Mod => Some(a.wrapping_rem(b)),
                DuckIntDiv if b == 0 => return Err("Division by zero".into()),
                DuckIntDiv => a.checked_div(b),
                _ => unreachable!(),
            }
            .and_then(|n| Self::from_integer(n, self.ty().max(r.ty())))
            .ok_or_else(|| "integer overflow".into());
        }
        if let (Self::Float(a), Self::Float(b)) = (self, r) {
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

// Text rounds half away from zero. Shift the decimal point before rounding
// so BIGINT and HUGEINT never lose significant digits to binary floating point.
fn parse_integer(s: &str) -> Result<i128> {
    const INVALID: &str = "invalid numeric cast";
    const RANGE: &str = "integer out of range";
    if !s.contains(['.', 'e', 'E']) {
        return s.parse().map_err(|_| INVALID.into());
    }
    let sign = if s.starts_with('-') { -1 } else { 1 };
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().map_err(|_| INVALID)?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = whole.bytes().chain(fraction.bytes());
    if mantissa.is_empty() || mantissa == "." || !digits.clone().all(|d| d.is_ascii_digit()) {
        return Err(INVALID.into());
    }
    let point = whole.len() as i64 + i64::from(exponent);
    if point < 0 {
        return Ok(0);
    }
    let mut value = 0i128;
    for d in digits.by_ref().take(point as usize) {
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(sign * i128::from(d - b'0')))
            .ok_or(RANGE)?;
    }
    let padding = point - (whole.len() + fraction.len()) as i64;
    if padding > 0 && value != 0 {
        let scale = 10i128.checked_pow(padding as u32).ok_or(RANGE)?;
        value = value.checked_mul(scale).ok_or(RANGE)?;
    }
    if digits.next().is_some_and(|d| d >= b'5') {
        value = value.checked_add(sign).ok_or(RANGE)?;
    }
    Ok(value)
}

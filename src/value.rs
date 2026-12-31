use super::{Result, Token};
use std::fmt;
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) enum Type {
    Null,
    Mixed,
    MixedWithBlob,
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
    Blob,
    Uuid,
    TextList,
}
impl Type {
    pub fn is_mixed(self) -> bool {
        matches!(self, Self::Mixed | Self::MixedWithBlob)
    }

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
            (Self::Blob | Self::MixedWithBlob, _) | (_, Self::Blob | Self::MixedWithBlob) => {
                Self::MixedWithBlob
            }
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
            "varchar" | "text" | "string" => Ok(Self::Text),
            "blob" | "bytea" => Ok(Self::Blob),
            "uuid" => Ok(Self::Uuid),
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
    Blob(Box<[u8]>),
    Uuid(u128),
    TextList(Vec<Option<String>>),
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
            Self::Text(s) => write!(f, "{s}"),
            Self::Uuid(n) => write!(
                f,
                "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                n >> 96,
                (n >> 80) as u16,
                (n >> 64) as u16,
                (n >> 48) as u16,
                n & 0xffff_ffff_ffff
            ),
            Self::Blob(bytes) => {
                for &b in bytes {
                    if (32..127).contains(&b) && !matches!(b, b'\\' | b'\'' | b'"') {
                        write!(f, "{}", char::from(b))?;
                    } else {
                        write!(f, "\\x{b:02X}")?;
                    }
                }
                Ok(())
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
fn parse_uuid(input: &str) -> Result<u128> {
    let digits = match input.strip_prefix('{') {
        Some(inner) => inner.strip_suffix('}').ok_or("invalid UUID")?,
        None => input,
    };
    let mut n = 0_u128;
    let mut count = 0;
    for byte in digits.bytes().filter(|&b| b != b'-') {
        if count == 32 {
            return Err("invalid UUID".into());
        }
        let digit = char::from(byte).to_digit(16).ok_or("invalid UUID")?;
        n = (n << 4) | u128::from(digit);
        count += 1;
    }
    (count == 32)
        .then_some(n)
        .ok_or_else(|| "invalid UUID".into())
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
            Self::Blob(_) => Type::Blob,
            Self::Uuid(_) => Type::Uuid,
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
        if t == Type::Uuid {
            return match self {
                Self::Text(s) => parse_uuid(&s).map(Self::Uuid),
                Self::Blob(bytes) => Ok(Self::Uuid(u128::from_be_bytes(
                    bytes
                        .as_ref()
                        .try_into()
                        .map_err(|_| "UUID requires a 16-byte BLOB")?,
                ))),
                _ => Err("expected string or BLOB for UUID cast".into()),
            };
        }
        if t == Type::Blob {
            return match self {
                Self::Uuid(n) => Ok(Self::Blob(Box::new(n.to_be_bytes()))),
                Self::Text(s) => Ok(Self::Blob(super::blob::parse(&s)?)),
                _ => Err("expected string for BLOB cast".into()),
            };
        }
        if let Self::Text(s) = self {
            return Self::cast_numeric_text(s, t);
        }
        if t.integer()
            && let Some(n) = self.integer()
        {
            return Self::from_integer(n, t).ok_or_else(|| "integer out of range".into());
        }
        let n = self.real()?;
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
    fn cast_numeric_text(mut s: String, t: Type) -> Result<Self> {
        if t.integer() {
            let radix = match s.trim_start_matches(numeric_space).as_bytes() {
                [b'0', b'x' | b'X', ..] => 16,
                [b'0', b'b' | b'B', ..] => 2,
                _ => 10,
            };
            remove_digit_separators(&mut s, radix)?;
            let n = if radix == 10 {
                parse_integer(s.trim_matches(numeric_space))?
            } else {
                let digits = &s.trim_start_matches(numeric_space)[2..];
                if digits.starts_with(['+', '-']) {
                    return Err("invalid numeric cast".into());
                }
                i128::from_str_radix(digits, radix).map_err(|_| "invalid numeric cast")?
            };
            return Self::from_integer(n, t).ok_or_else(|| "integer out of range".into());
        }
        if !matches!(t, Type::Float | Type::Double) {
            return Err("invalid numeric cast".into());
        }
        let separator = s.trim_start_matches(numeric_space).find('_');
        if separator.is_some() {
            let padding = float_separator_padding(&s);
            remove_digit_separators(&mut s, 10)?;
            if padding > 0 {
                let end = s
                    .find(['.', 'e', 'E'])
                    .unwrap_or(s.trim_end_matches(numeric_space).len());
                s.insert_str(end, &"0".repeat(padding));
            }
        }
        let s = s.trim_matches(numeric_space);
        if t == Type::Float {
            parse_float_text(s, separator).map(Self::Float)
        } else {
            parse_float_text(s, separator).map(Self::Real)
        }
        .map_err(|_| "invalid numeric cast".into())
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
    // Predicate coercion must not change the ordering of mixed sort keys.
    pub(crate) fn compare_sql(&self, other: &Self) -> Result<std::cmp::Ordering> {
        match (self, other) {
            (Self::Uuid(a), Self::Text(b)) => Ok(a.cmp(&parse_uuid(b)?)),
            (Self::Text(a), Self::Uuid(b)) => Ok(parse_uuid(a)?.cmp(b)),
            _ => self.compare(other),
        }
    }
    pub(crate) fn compare(&self, other: &Self) -> Result<std::cmp::Ordering> {
        if let (Some(a), Some(b)) = (self.integer(), other.integer()) {
            return Ok(a.cmp(&b));
        }
        match (self, other) {
            (Self::Text(a), Self::Text(b)) => Ok(a.cmp(b)),
            (Self::Blob(a), Self::Blob(b)) => Ok(a.cmp(b)),
            (Self::Uuid(a), Self::Uuid(b)) => Ok(a.cmp(b)),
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
        if *op == StringConcat {
            return Ok(match (self, r) {
                (Self::Blob(a), Self::Blob(b)) => {
                    Self::Blob([a.as_ref(), b.as_ref()].concat().into())
                }
                (a, b) => Self::Text(format!("{a}{b}")),
            });
        }
        if matches!(op, Eq | Neq | Gt | Lt | GtEq | LtEq) {
            // Decode here for both bound comparisons and pre-binding CASE pruning.
            let ord = match (self, r) {
                (Self::Blob(bytes), Self::Text(s)) => bytes.cmp(&super::blob::parse(s)?),
                (Self::Text(s), Self::Blob(bytes)) => super::blob::parse(s)?.cmp(bytes),
                _ => self.compare_sql(r)?,
            };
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
                Mod | DuckIntDiv if b == 0 => return Err("Division by zero".into()),
                Mod => Some(a.wrapping_rem(b)),
                DuckIntDiv => a.checked_div(b),
                _ => unreachable!(),
            }
            .and_then(|n| Self::from_integer(n, self.ty().max(r.ty())))
            .ok_or_else(|| "integer overflow".into());
        }
        // Convert integers directly to f32: rounding through f64 can change the remainder.
        if *op == Mod {
            match (self, r) {
                (Self::Float(a), b) if let Some(n) = b.integer() => {
                    return Ok(Self::Float(a % n as f32));
                }
                (a, Self::Float(b)) if let Some(n) = a.integer() => {
                    return Ok(Self::Float(n as f32 % b));
                }
                _ => {}
            }
        }
        if let (Self::Float(a), Self::Float(b)) = (self, r) {
            return Ok(Self::Float(match op {
                Plus => a + b,
                Minus => a - b,
                Mul => a * b,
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
            Mod => a % b,
            Div => a / b,
            DuckIntDiv if b == 0. => return Err("Division by zero".into()),
            DuckIntDiv => a / b,
            _ => unreachable!(),
        }))
    }
}

fn numeric_space(c: char) -> bool {
    c.is_ascii_whitespace() || c == '\x0b'
}

// Pinned DuckDB fast_float counts the remaining whole-part bytes as
// exponent positions after consuming 19 significant digits and a separator.
fn float_separator_padding(s: &str) -> usize {
    let mut significant = 0;
    let mut padding = 0;
    for b in s
        .trim_start_matches(numeric_space)
        .trim_start_matches(['+', '-'])
        .bytes()
    {
        match b {
            b'_' if significant > 19 => padding += 1,
            b'_' => (),
            b'0' if significant == 0 => (),
            b'0'..=b'9' => significant += 1,
            _ => break,
        }
    }
    padding
}

// When the first 19 significant digits don't determine rounding, pinned
// fast_float reparses the original text, stopping at the first underscore.
fn parse_float_text<T: std::str::FromStr + PartialEq>(
    s: &str,
    separator: Option<usize>,
) -> std::result::Result<T, T::Err> {
    let value = s.parse()?;
    let Some(end) = separator.filter(|_| s.len() > 19) else {
        return Ok(value);
    };
    let unsigned = s.trim_start_matches(['+', '-']);
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = whole
        .bytes()
        .chain(fraction.bytes())
        .skip_while(|&b| b == b'0');
    let count = digits.clone().count();
    if count > 19
        && let Ok(exp) = exponent.parse::<i32>()
    {
        let prefix = digits
            .take(19)
            .fold(0u64, |n, b| n * 10 + u64::from(b - b'0'));
        let scale = i64::from(exp) + count as i64 - 19 - fraction.len() as i64;
        let lower = format!("{prefix}e{scale}").parse::<T>()?;
        let upper = format!("{}e{scale}", prefix + 1).parse::<T>()?;
        if lower != upper {
            return s[..end].parse();
        }
    }
    Ok(value)
}

fn remove_digit_separators(s: &mut String, radix: u32) -> Result<()> {
    if !s.contains('_') {
        return Ok(());
    }
    let bytes = s.as_bytes();
    let digit = |b: &u8| char::from(*b).is_digit(radix);
    for (i, _) in s.match_indices('_') {
        if i == 0 || !digit(&bytes[i - 1]) || !bytes.get(i + 1).is_some_and(digit) {
            return Err("invalid numeric cast".into());
        }
    }
    s.retain(|c| c != '_');
    Ok(())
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

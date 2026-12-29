use super::decimal::Decimal;
use super::structs::Schema;
use super::{Error, Result, Token};
use num_bigint::BigInt;
use num_traits::{FromPrimitive, Signed, ToPrimitive, Zero};
use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

// Integer families are ordered by width for common type inference.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) enum Type {
    Null,
    Bool,
    Date,
    Timestamp,
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    HugeInt,
    UTinyInt,
    USmallInt,
    UInt,
    UBigInt,
    UHugeInt,
    BigNum,
    Float,
    Double,
    Text,
    Decimal(u32, u32),
    Mixed,
    List(Arc<Type>),
    Struct(Arc<Schema>),
    Union(Arc<Schema>),
}
impl Type {
    pub fn list(self) -> Self {
        if self == Self::Mixed || self.depth() >= 64 {
            Self::Mixed
        } else {
            Self::List(Arc::new(self))
        }
    }
    pub fn child(&self) -> Result<Self> {
        match self {
            Self::List(child) => Ok(child.as_ref().clone()),
            _ => Err("expected list".into()),
        }
    }
    pub fn depth(&self) -> usize {
        match self {
            Self::List(t) => 1 + t.depth(),
            Self::Struct(s) | Self::Union(s) => s.depth,
            _ => 0,
        }
    }
    pub fn stored(&self) -> Self {
        match self {
            Self::Null => Self::Int,
            Self::List(t) => t.stored().list(),
            Self::Struct(s) => s.stored(),
            _ => self.clone(),
        }
    }

    pub fn temporal(&self) -> bool {
        matches!(self, Self::Date | Self::Timestamp)
    }
    pub fn storage_name(&self) -> &'static str {
        match self {
            Self::TinyInt => "INT8",
            Self::SmallInt => "INT16",
            Self::Int => "INT32",
            Self::BigInt => "INT64",
            Self::HugeInt => "INT128",
            Self::UTinyInt => "UINT8",
            Self::USmallInt => "UINT16",
            Self::UInt => "UINT32",
            Self::UBigInt => "UINT64",
            Self::UHugeInt => "UINT128",
            Self::Float => "FLOAT",
            Self::Double => "DOUBLE",
            _ => unreachable!(),
        }
    }
    pub fn unsigned(&self) -> bool {
        matches!(
            self,
            Self::UTinyInt | Self::USmallInt | Self::UInt | Self::UBigInt | Self::UHugeInt
        )
    }
    pub fn integer(&self) -> bool {
        self.unsigned()
            || matches!(
                self,
                Self::TinyInt | Self::SmallInt | Self::Int | Self::BigInt | Self::HugeInt
            )
    }
    pub fn common(self, other: Self) -> Self {
        match (self, other) {
            (Self::Null, t) | (t, Self::Null) => t,
            (a, b) if a == b => a,
            (Self::Union(a), Self::Union(b)) if a.fields.len() == 1 && b.fields.len() == 1 => {
                match a.common(&b) {
                    Self::Struct(schema) if schema.fields.len() == 1 => Self::Union(schema),
                    _ => Self::Mixed,
                }
            }
            (Self::Union(_), _) | (_, Self::Union(_)) => Self::Mixed,
            (Self::Struct(a), Self::Struct(b)) => a.common(&b),
            (Self::Struct(_), _) | (_, Self::Struct(_)) => Self::Mixed,
            (Self::List(a), Self::List(b)) => (*a).clone().common((*b).clone()).list(),
            (Self::List(..), _) | (_, Self::List(..)) => Self::Mixed,
            (a, b) if a.temporal() && b.temporal() => Self::Timestamp,
            (Self::BigNum, Self::Decimal(..)) | (Self::Decimal(..), Self::BigNum) => Self::Double,
            (a @ Self::Decimal(..), b) | (a, b @ Self::Decimal(..)) => a.decimal_result(b, None),
            (Self::BigNum, t) | (t, Self::BigNum) if t.integer() => Self::BigNum,
            (Self::BigNum, Self::Float | Self::Double)
            | (Self::Float | Self::Double, Self::BigNum) => Self::Double,
            (a, b) if a.integer() && b.integer() => {
                if a.unsigned() == b.unsigned() {
                    return a.max(b);
                }
                let (unsigned, signed) = if a.unsigned() { (a, b) } else { (b, a) };
                signed.max(match unsigned {
                    Self::UTinyInt => Self::SmallInt,
                    Self::USmallInt => Self::Int,
                    Self::UInt => Self::BigInt,
                    Self::UBigInt => Self::HugeInt,
                    Self::UHugeInt => Self::Double,
                    _ => unreachable!(),
                })
            }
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
            "utinyint" | "uint8" => Ok(Self::UTinyInt),
            "usmallint" | "uint16" => Ok(Self::USmallInt),
            "uinteger" | "uint32" => Ok(Self::UInt),
            "ubigint" | "uint64" => Ok(Self::UBigInt),
            "uhugeint" | "uint128" => Ok(Self::UHugeInt),
            "bignum" | "varint" => Ok(Self::BigNum),
            "bool" | "boolean" => Ok(Self::Bool),
            "date" => Ok(Self::Date),
            "timestamp" | "datetime" => Ok(Self::Timestamp),
            "real" | "float" => Ok(Self::Float),
            "double" | "float8" => Ok(Self::Double),
            "varchar" | "text" | "string" => Ok(Self::Text),
            _ => Err(format!("unsupported type {s}").into()),
        }
    }
}
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Value {
    Bool(bool),
    Date(super::Date),
    Timestamp(super::Timestamp),
    Null,
    TinyInt(i8),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    HugeInt(i128),
    UTinyInt(u8),
    USmallInt(u16),
    UInt(u32),
    UBigInt(u64),
    UHugeInt(u128),
    BigNum(Box<BigInt>),
    Decimal(Box<Decimal>),
    Float(f32),
    Real(f64),
    Text(String),
    List(Arc<super::List>),
    Struct(Arc<super::Struct>),
    Union(Arc<super::Union>),
}
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Bool(b) => write!(f, "{b}"),
            Self::Date(d) => d.fmt(f),
            Self::Timestamp(t) => t.fmt(f),
            Self::Null => write!(f, "NULL"),
            Self::TinyInt(n) => write!(f, "{n}"),
            Self::SmallInt(n) => write!(f, "{n}"),
            Self::Int(n) => write!(f, "{n}"),
            Self::BigInt(n) => write!(f, "{n}"),
            Self::HugeInt(n) => write!(f, "{n}"),
            Self::UTinyInt(n) => write!(f, "{n}"),
            Self::USmallInt(n) => write!(f, "{n}"),
            Self::UInt(n) => write!(f, "{n}"),
            Self::UBigInt(n) => write!(f, "{n}"),
            Self::UHugeInt(n) => write!(f, "{n}"),
            Self::Decimal(d) => d.fmt(f),
            Self::BigNum(n) => write!(f, "{n}"),
            Self::Float(n) => write!(f, "{n:?}"),
            Self::Real(n) => write!(f, "{n:?}"),
            Self::Text(s) => write!(f, "{s}"),
            Self::Struct(v) => v.fmt(f),
            Self::Union(v) => v.payload.fmt(f),
            Self::List(l) => l.fmt(f),
        }
    }
}
impl Value {
    pub(crate) fn ty(&self) -> Type {
        match self {
            Self::Null => Type::Null,
            Self::Bool(_) => Type::Bool,
            Self::Date(_) => Type::Date,
            Self::Timestamp(_) => Type::Timestamp,
            Self::TinyInt(_) => Type::TinyInt,
            Self::SmallInt(_) => Type::SmallInt,
            Self::Int(_) => Type::Int,
            Self::BigInt(_) => Type::BigInt,
            Self::HugeInt(_) => Type::HugeInt,
            Self::UTinyInt(_) => Type::UTinyInt,
            Self::USmallInt(_) => Type::USmallInt,
            Self::UInt(_) => Type::UInt,
            Self::UBigInt(_) => Type::UBigInt,
            Self::UHugeInt(_) => Type::UHugeInt,
            Self::Decimal(d) => Type::Decimal(d.width, d.scale),
            Self::BigNum(_) => Type::BigNum,
            Self::Float(_) => Type::Float,
            Self::Real(_) => Type::Double,
            Self::Text(_) => Type::Text,
            Self::Struct(v) => Type::Struct(v.schema.clone()),
            Self::Union(v) => Type::Union(v.schema.clone()),
            Self::List(l) => l.ty.clone(),
        }
    }
    pub(crate) fn number(n: &str) -> Result<Self> {
        if n.contains('.') && !n.contains(['e', 'E']) {
            return Decimal::literal(n);
        }
        if n.contains(['e', 'E']) {
            n.parse().map(Self::Real).map_err(|_| "invalid real".into())
        } else {
            n.parse()
                .map(Self::Int)
                .or_else(|_| n.parse().map(Self::BigInt))
                .or_else(|_| n.parse().map(Self::HugeInt))
                .or_else(|_| n.parse().map(Self::UHugeInt))
                .or_else(|_| parse_bignum(n).map(|v| Self::BigNum(Box::new(v))).ok_or(()))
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
            Self::UTinyInt(n) => Some((*n).into()),
            Self::USmallInt(n) => Some((*n).into()),
            Self::UInt(n) => Some((*n).into()),
            Self::UBigInt(n) => Some((*n).into()),
            Self::UHugeInt(n) => i128::try_from(*n).ok(),
            _ => None,
        }
    }
    pub(crate) fn unsigned(&self) -> Option<u128> {
        match self {
            Self::UTinyInt(n) => Some((*n).into()),
            Self::USmallInt(n) => Some((*n).into()),
            Self::UInt(n) => Some((*n).into()),
            Self::UBigInt(n) => Some((*n).into()),
            Self::UHugeInt(n) => Some(*n),
            _ => None,
        }
    }
    fn from_unsigned(n: u128, t: &Type) -> Option<Self> {
        match t {
            Type::UTinyInt => u8::try_from(n).ok().map(Self::UTinyInt),
            Type::USmallInt => u16::try_from(n).ok().map(Self::USmallInt),
            Type::UInt => u32::try_from(n).ok().map(Self::UInt),
            Type::UBigInt => u64::try_from(n).ok().map(Self::UBigInt),
            Type::UHugeInt => Some(Self::UHugeInt(n)),
            _ => None,
        }
    }
    fn from_integer(n: i128, t: &Type) -> Option<Self> {
        match t {
            Type::TinyInt => i8::try_from(n).ok().map(Self::TinyInt),
            Type::SmallInt => i16::try_from(n).ok().map(Self::SmallInt),
            Type::Int => i32::try_from(n).ok().map(Self::Int),
            Type::BigInt => i64::try_from(n).ok().map(Self::BigInt),
            Type::HugeInt => Some(Self::HugeInt(n)),
            _ if t.unsigned() => Self::from_unsigned(n.try_into().ok()?, t),
            _ => None,
        }
    }
    pub(crate) fn exact_integer(&self) -> Option<Cow<'_, BigInt>> {
        Some(match self {
            Self::BigNum(n) => Cow::Borrowed(n),
            Self::UHugeInt(n) => Cow::Owned((*n).into()),
            _ => Cow::Owned(self.integer()?.into()),
        })
    }
    fn to_bignum(&self) -> Result<BigInt> {
        match self {
            Self::Text(s) => parse_bignum(s).ok_or_else(|| {
                Error::BigNumConversion(format!("Could not convert string '{s}' to Bignum"))
            }),
            Self::Float(_) | Self::Real(_) => BigInt::from_f64(self.real()?.round_ties_even())
                .ok_or(Error::Conversion("Cannot cast non-finite value to BIGNUM")),
            _ => self
                .exact_integer()
                .map(Cow::into_owned)
                .ok_or_else(|| "unsupported BIGNUM cast".into()),
        }
    }
    pub(crate) fn real(&self) -> Result<f64> {
        match self {
            Self::TinyInt(n) => Ok((*n).into()),
            Self::SmallInt(n) => Ok((*n).into()),
            Self::Int(n) => Ok((*n).into()),
            Self::BigInt(n) => Ok(*n as f64),
            Self::HugeInt(n) => Ok(*n as f64),
            Self::UTinyInt(n) => Ok((*n).into()),
            Self::USmallInt(n) => Ok((*n).into()),
            Self::UInt(n) => Ok((*n).into()),
            Self::UBigInt(n) => Ok(*n as f64),
            Self::UHugeInt(n) => Ok(*n as f64),
            Self::Decimal(d) => d
                .to_string()
                .parse::<f64>()
                .ok()
                .filter(|x| x.is_finite())
                .ok_or_else(|| {
                    Error::DecimalConversion(format!(
                        "Casting value \"{d}\" to type DOUBLE failed: value is out of range!"
                    ))
                }),
            Self::BigNum(n) => n.to_f64().filter(|x| x.is_finite()).ok_or_else(|| {
                Error::BigNumConversion(format!("Could not convert bignum '{n}' to Double"))
            }),
            Self::Float(n) => Ok((*n).into()),
            Self::Real(n) => Ok(*n),
            _ => Err("expected number".into()),
        }
    }
    pub(crate) fn as_timestamp(&self) -> Result<super::Timestamp> {
        match self {
            Self::Timestamp(t) => Ok(*t),
            Self::Text(s) => super::Timestamp::parse(s),
            Self::Date(d) => super::Timestamp::new(*d, 0),
            _ => Err("unsupported TIMESTAMP cast".into()),
        }
    }
    pub(crate) fn cast_child(self, source: &Type, target: &Type, trying: bool) -> Result<Self> {
        if let Type::Union(schema) = target {
            let result = super::Union::convert(self, source, schema.clone(), trying);
            return if trying {
                Ok(result.unwrap_or(Self::Null))
            } else {
                result
            };
        }
        if trying {
            self.try_cast(target.clone())
        } else {
            self.cast(target.clone())
        }
    }

    pub(crate) fn try_cast(self, t: Type) -> Result<Self> {
        if let Type::Struct(schema) = &t
            && let Self::Struct(v) = self
        {
            return Arc::unwrap_or_clone(v).convert(schema.clone(), true);
        }
        // Conversion errors null the affected element, not the containing list.
        if matches!(t, Type::List(..))
            && let Self::List(list) = self
        {
            let child = t.child()?;
            let source = list.ty.child()?;
            return super::List::convert(t, Arc::unwrap_or_clone(list).values, |v| {
                v.cast_child(&source, &child, true)
            });
        }
        match self.cast(t) {
            Err(
                Error::Conversion(_)
                | Error::IntegerConversion(_)
                | Error::DecimalConversion(_)
                | Error::BigNumConversion(_)
                | Error::InvalidNumericText,
            ) => Ok(Self::Null),
            result => result,
        }
    }
    // Reuse the bound type for repeated projections, without cloning a schema per row.
    pub(crate) fn needs_cast(&self, t: &Type) -> bool {
        match (self, t) {
            (Self::Null, _)
            | (Self::Int(_), Type::Int)
            | (Self::BigInt(_), Type::BigInt)
            | (Self::Text(_), Type::Text) => false,
            (Self::Struct(v), Type::Struct(s)) => &v.schema != s,
            (Self::List(v), Type::List(_)) => &v.ty != t,
            _ => &self.ty() != t,
        }
    }
    pub(crate) fn cast_to(self, t: &Type) -> Result<Self> {
        if self.needs_cast(t) {
            self.cast(t.clone())
        } else {
            Ok(self)
        }
    }
    pub(crate) fn cast(self, t: Type) -> Result<Self> {
        if self == Self::Null || self.ty() == t {
            return Ok(self);
        }
        if let Type::Union(schema) = t {
            let source = self.ty();
            return super::Union::convert(self, &source, schema, false);
        }
        if let Type::Struct(schema) = t {
            let Self::Struct(v) = self else {
                return Err("expected struct".into());
            };
            return Arc::unwrap_or_clone(v).convert(schema, false);
        }
        if matches!(t, Type::List(..)) {
            let Self::List(l) = self else {
                return Err("expected list".into());
            };
            let source = l.ty.child()?;
            let child = t.child()?;
            return super::List::convert(t, Arc::unwrap_or_clone(l).values, |v| {
                v.cast_child(&source, &child, false)
            });
        }
        if t == Type::Timestamp {
            return self.as_timestamp().map(Self::Timestamp);
        }
        if t == Type::Date {
            return match self {
                Self::Text(s) => super::Date::parse(&s).map(Self::Date),
                Self::Timestamp(t) => Ok(Self::Date(t.date())),
                _ => Err("unsupported DATE cast".into()),
            };
        }
        if t == Type::Text {
            if let Self::Decimal(d) = &self
                && d.width == d.scale
            {
                return Ok(Self::Text(d.to_string().replacen("0.", ".", 1)));
            }
            return Ok(Self::Text(self.to_string()));
        }
        if let Type::Decimal(w, s) = t {
            return Decimal::convert(&self, w, s);
        }
        if let Self::Decimal(d) = &self {
            return match t {
                Type::Bool => Ok(Self::Bool(!d.coefficient.is_zero())),
                Type::Float => d
                    .to_string()
                    .parse::<f32>()
                    .ok()
                    .filter(|x| x.is_finite())
                    .map(Self::Float)
                    .ok_or_else(|| {
                        Error::DecimalConversion(format!(
                            "Casting value \"{d}\" to type FLOAT failed: value is out of range!"
                        ))
                    }),
                Type::Double => self.real().map(Self::Real),
                Type::BigNum => Ok(Self::BigNum(Box::new(d.rescale(0)))),
                t if t.integer() => {
                    let n = d.rescale(0);
                    let result = if t.unsigned() {
                        n.to_u128().and_then(|x| Self::from_unsigned(x, &t))
                    } else {
                        n.to_i128().and_then(|x| Self::from_integer(x, &t))
                    };
                    result.ok_or_else(|| {
                        Error::IntegerConversion(format!(
                            "Failed to cast decimal value {d} to type {}",
                            t.storage_name()
                        ))
                    })
                }
                _ => Err("unsupported decimal cast".into()),
            };
        }
        if t == Type::BigNum {
            return self.to_bignum().map(|n| Self::BigNum(Box::new(n)));
        }
        if let Self::BigNum(n) = &self {
            if t == Type::Double {
                return self.real().map(Self::Real);
            }
            if !t.integer() {
                return Err("unsupported BIGNUM cast".into());
            }
            let value = if t.unsigned() {
                n.to_u128().and_then(|v| Self::from_unsigned(v, &t))
            } else {
                n.to_i128().and_then(|v| Self::from_integer(v, &t))
            };
            let name = t.sql_name()?;
            return value.ok_or_else(|| {
                Error::BigNumConversion(format!("BIGNUM value {n} is out of range for type {name}"))
            });
        }
        if let Self::Text(s) = &self {
            let s = s.trim();
            // DuckDB accepts digit separators and radix prefixes not handled here.
            // Don't report those parser limitations as conversion errors.
            let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
            if s.contains('_')
                || ["0x", "0X", "0b", "0B"]
                    .iter()
                    .any(|prefix| unsigned.starts_with(prefix))
            {
                return Err("unsupported numeric text syntax".into());
            }
            return match t {
                Type::Float => s
                    .parse()
                    .map(Self::Float)
                    .map_err(|_| Error::InvalidNumericText),
                Type::Double => s
                    .parse()
                    .map(Self::Real)
                    .map_err(|_| Error::InvalidNumericText),
                _ if t.integer() => {
                    if t.unsigned()
                        && s.strip_prefix('-')
                            .is_some_and(|digits| !digits.bytes().all(|d| d == b'0'))
                    {
                        return Err(Error::InvalidNumericText);
                    }
                    let magnitude = parse_magnitude(s)?;
                    if t.unsigned() {
                        return Self::from_unsigned(magnitude, &t).ok_or(Error::InvalidNumericText);
                    }
                    let n = if s.starts_with('-') && magnitude == i128::MIN.unsigned_abs() {
                        i128::MIN
                    } else {
                        let n = i128::try_from(magnitude)
                            .map_err(|_| Error::Conversion("integer out of range"))?;
                        if s.starts_with('-') { -n } else { n }
                    };
                    Self::from_integer(n, &t).ok_or(Error::Conversion("integer out of range"))
                }
                _ => Err("expected number".into()),
            };
        }
        if let Some(n) = self.unsigned() {
            match t {
                Type::Bool => return Ok(Self::Bool(n != 0)),
                // Avoid rounding to DOUBLE first, even for values below 2^64.
                Type::Float => return Ok(Self::Float(n as f32)),
                _ if t.unsigned() => {
                    return Self::from_unsigned(n, &t)
                        .ok_or_else(|| Error::integer_conversion(self.ty(), t, &self));
                }
                _ => {}
            }
        }
        if t.integer() && self.ty().integer() {
            return self
                .integer()
                .and_then(|n| Self::from_integer(n, &t))
                .ok_or_else(|| Error::integer_conversion(self.ty(), t, &self));
        }
        if let Self::Bool(b) = self
            && t.unsigned()
        {
            return Self::from_unsigned(u128::from(b), &t).ok_or("invalid boolean cast".into());
        }
        let n = self.real()?;
        let rounded = n.round_ties_even();
        if t.unsigned() {
            if (0.0..(u128::MAX as f64)).contains(&rounded)
                && let Some(value) = Self::from_unsigned(rounded as u128, &t)
            {
                return Ok(value);
            }
            return Err(Error::integer_conversion(self.ty(), t, &self));
        }
        match t {
            _ if t.integer() && (i128::MIN as f64..-(i128::MIN as f64)).contains(&rounded) => {
                Self::from_integer(rounded as i128, &t)
                    .ok_or(Error::Conversion("integer out of range"))
            }
            Type::Float if n.is_finite() && !(n as f32).is_finite() => {
                Err(Error::Conversion("float out of range"))
            }
            Type::Float => Ok(Self::Float(n as f32)),
            Type::Double => Ok(Self::Real(n)),
            _ if t.integer() => Err(Error::Conversion("integer out of range")),
            _ => Err("integer out of range".into()),
        }
    }
    pub(crate) fn unary(self, abs: bool) -> Result<Self> {
        if let Self::Decimal(mut d) = self {
            if !abs || d.coefficient.is_negative() {
                d.coefficient = -d.coefficient;
            }
            return Ok(Self::Decimal(d));
        }
        if let Self::BigNum(n) = self {
            return Ok(Self::BigNum(Box::new(if abs { n.abs() } else { -*n })));
        }
        if let Some(n) = self.unsigned() {
            return if abs || n == 0 {
                Ok(self)
            } else {
                Err(Error::Overflow(
                    "Overflow in negation of numeric value!".into(),
                ))
            };
        }
        if let Some(n) = self.integer() {
            return if abs {
                n.checked_abs()
            } else {
                n.checked_neg()
            }
            .and_then(|n| Self::from_integer(n, &self.ty()))
            .ok_or_else(|| {
                Error::Overflow(if abs {
                    format!("Overflow on abs({n})")
                } else {
                    "Overflow in negation of numeric value!".into()
                })
            });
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
        if let (Self::Union(a), Self::Union(b)) = (self, other) {
            if a.schema != b.schema {
                return Err("incompatible UNION types".into());
            }
            return match a.index.cmp(&b.index) {
                std::cmp::Ordering::Equal => super::list::compare_children(
                    std::slice::from_ref(&a.payload),
                    std::slice::from_ref(&b.payload),
                ),
                order => Ok(order),
            };
        }
        if let (Self::Struct(a), Self::Struct(b)) = (self, other) {
            if a.schema != b.schema {
                let ty = self.ty().common(other.ty());
                if ty == Type::Mixed {
                    return Err("incompatible structs".into());
                }
                return self
                    .clone()
                    .cast(ty.clone())?
                    .compare(&other.clone().cast(ty)?);
            }
            return a.compare(b);
        }
        if matches!(self, Self::Decimal(_)) || matches!(other, Self::Decimal(_)) {
            let scale = |v: &Value| match v {
                Self::Decimal(d) => Some(d.scale),
                Self::BigNum(_) => Some(0),
                _ if v.ty().integer() => Some(0),
                _ => None,
            };
            if let (Some(x), Some(y)) = (scale(self), scale(other)) {
                return Ok(self.scaled(x.max(y))?.cmp(&other.scaled(x.max(y))?));
            }
        }
        if (matches!(self, Self::BigNum(_)) || matches!(other, Self::BigNum(_)))
            && let (Some(a), Some(b)) = (self.exact_integer(), other.exact_integer())
        {
            return Ok(a.cmp(&b));
        }
        if let (Some(a), Some(b)) = (self.unsigned(), other.unsigned()) {
            return Ok(a.cmp(&b));
        }
        // Only UHUGEINT values above i128::MAX cannot use the signed comparison.
        if self.ty().integer() && other.ty().integer() {
            return Ok(self.integer().is_none().cmp(&other.integer().is_none()));
        }
        match (self, other) {
            (Self::List(a), Self::List(b)) => a.compare(b),
            (Self::Text(a), Self::Text(b)) => Ok(a.cmp(b)),
            (Self::Bool(a), Self::Bool(b)) => Ok(a.cmp(b)),
            (Self::Date(a), Self::Date(b)) => Ok(a.cmp(b)),
            (Self::Timestamp(a), Self::Timestamp(b)) => Ok(a.cmp(b)),
            _ => {
                let (a, b) = (self.real()?, other.real()?);
                // DuckDB treats all NaNs as equal and greater than +infinity.
                Ok(a.partial_cmp(&b)
                    .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan())))
            }
        }
    }
    pub(crate) fn compare_promoted(&self, other: &Self) -> Result<std::cmp::Ordering> {
        match (self, other) {
            (Self::Timestamp(a), Self::Date(b)) => Ok(a.cmp(&super::Timestamp::new(*b, 0)?)),
            (Self::Date(a), Self::Timestamp(b)) => Ok(super::Timestamp::new(*a, 0)?.cmp(b)),
            _ => self.compare(other),
        }
    }
    fn signed_binary(a: i128, b: i128, op: &Token, ty: Type) -> Result<Self> {
        use Token::*;
        match op {
            Plus => a.checked_add(b),
            Minus => a.checked_sub(b),
            Mul => a.checked_mul(b),
            Mod if b == 0 => return Ok(Self::Null),
            Mod => Some(a.wrapping_rem(b)),
            DuckIntDiv if b == 0 => return Err(Error::DivisionByZero),
            DuckIntDiv => a.checked_div(b),
            _ => unreachable!(),
        }
        .and_then(|n| Self::from_integer(n, &ty))
        .ok_or_else(|| Error::overflow(op, ty, a, b))
    }
    pub(crate) fn binary(&self, op: &Token, r: &Self) -> Result<Self> {
        use Token::*;
        if matches!(self, Self::Null) || matches!(r, Self::Null) {
            return Ok(Self::Null);
        }
        if matches!(op, Eq | Neq | Gt | Lt | GtEq | LtEq) {
            // Coerce strings for predicates only: mixed sort keys must have
            // a single total order, not alternate lexical and calendar order.
            let ord = match (self, r) {
                (Self::Timestamp(a), Self::Text(s)) => a.cmp(&super::Timestamp::parse(s)?),
                (Self::Text(s), Self::Timestamp(b)) => super::Timestamp::parse(s)?.cmp(b),
                (Self::Date(a), Self::Text(s)) => a.cmp(&super::Date::parse(s)?),
                (Self::Text(s), Self::Date(b)) => super::Date::parse(s)?.cmp(b),
                _ => self.compare_promoted(r)?,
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
        // Avoid constructing recursive types for the common integer widths.
        if *op != Div {
            match (self, r) {
                (Self::BigInt(a), Self::Int(b)) => {
                    return Self::signed_binary((*a).into(), (*b).into(), op, Type::BigInt);
                }
                (Self::Int(a), Self::BigInt(b)) => {
                    return Self::signed_binary((*a).into(), (*b).into(), op, Type::BigInt);
                }
                (Self::BigInt(a), Self::BigInt(b)) => {
                    return Self::signed_binary((*a).into(), (*b).into(), op, Type::BigInt);
                }
                (Self::Int(a), Self::Int(b)) => {
                    return Self::signed_binary((*a).into(), (*b).into(), op, Type::Int);
                }
                _ => {}
            }
        }
        if matches!(self, Self::Date(_)) || matches!(r, Self::Date(_)) {
            return super::Date::binary(self, op, r);
        }
        if matches!(self, Self::Decimal(_)) || matches!(r, Self::Decimal(_)) {
            match self.ty().decimal_result(r.ty(), Some(op)) {
                Type::Decimal(w, s) => return Decimal::binary(self, op, r, w, s),
                Type::Double => {}
                _ => return Err("unsupported decimal arithmetic".into()),
            }
        }
        let ty = self.ty().common(r.ty());
        if ty == Type::BigNum && *op != Div {
            let a = self.exact_integer().ok_or("expected integer")?;
            let b = r.exact_integer().ok_or("expected integer")?;
            let n = match op {
                Plus => &*a + &*b,
                Minus => &*a - &*b,
                Mul => &*a * &*b,
                Mod | DuckIntDiv if b.is_zero() => return Err(Error::DivisionByZero),
                Mod => &*a % &*b,
                DuckIntDiv => &*a / &*b,
                _ => unreachable!(),
            };
            return Ok(Self::BigNum(Box::new(n)));
        }
        if *op != Div
            && let (Some(a), Some(b)) = (self.unsigned(), r.unsigned())
        {
            return match op {
                Plus => a.checked_add(b),
                Minus => a.checked_sub(b),
                Mul => a.checked_mul(b),
                Mod | DuckIntDiv if b == 0 => return Err(Error::DivisionByZero),
                Mod => Some(a % b),
                DuckIntDiv => Some(a / b),
                _ => unreachable!(),
            }
            .and_then(|n| Self::from_unsigned(n, &ty))
            .ok_or_else(|| Error::overflow(op, ty, a, b));
        }
        if let (Some(a), Some(b)) = (self.integer(), r.integer())
            && *op != Div
            && ty.integer()
        {
            return Self::signed_binary(a, b, op, ty);
        }
        if let (Self::Float(a), Self::Float(b)) = (self, r) {
            return Ok(Self::Float(match op {
                Plus => a + b,
                Minus => a - b,
                Mul => a * b,
                Mod if *b == 0. => return Ok(Self::Null),
                Mod => a % b,
                DuckIntDiv if *b == 0. => return Err(Error::DivisionByZero),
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
            DuckIntDiv if b == 0. => return Err(Error::DivisionByZero),
            DuckIntDiv => a / b,
            _ => unreachable!(),
        }))
    }
}

// Unlike fixed-width casts, BIGNUM accepts neither exponents nor whitespace.
fn parse_bignum(s: &str) -> Option<BigInt> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut n = match whole.trim_start_matches('0') {
        "" => BigInt::zero(),
        digits => digits.parse::<BigInt>().ok()?,
    };
    if fraction.as_bytes().first().is_some_and(|&d| d >= b'5') {
        n += 1;
    }
    Some(if s.starts_with('-') { -n } else { n })
}

// Text rounds half away from zero. Shift the decimal point before rounding
// so even the largest UHUGEINT never loses digits to binary floating point.
fn parse_magnitude(s: &str) -> Result<u128> {
    const INVALID: Error = Error::InvalidNumericText;
    const RANGE: Error = Error::Conversion("integer out of range");

    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => {
            let exponent = e.parse::<i32>().map_err(|err| match err.kind() {
                std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
                    "unsupported numeric exponent".into()
                }
                _ => INVALID,
            })?;
            (m, i16::try_from(exponent).map_err(|_| INVALID)?)
        }
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = whole.bytes().chain(fraction.bytes());
    if mantissa.is_empty() || mantissa == "." || !digits.clone().all(|d| d.is_ascii_digit()) {
        return Err(INVALID);
    }
    let point = whole.len() as i64 + i64::from(exponent);
    if point < 0 {
        return Ok(0);
    }
    let mut value = 0u128;
    for d in digits.by_ref().take(point as usize) {
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(u128::from(d - b'0')))
            .ok_or(RANGE)?;
    }
    let padding = point - (whole.len() + fraction.len()) as i64;
    if padding > 0 && value != 0 {
        let scale = 10u128.checked_pow(padding as u32).ok_or(RANGE)?;
        value = value.checked_mul(scale).ok_or(RANGE)?;
    }
    if digits.next().is_some_and(|d| d >= b'5') {
        value = value.checked_add(1).ok_or(RANGE)?;
    }
    Ok(value)
}

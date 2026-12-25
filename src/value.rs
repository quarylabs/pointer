use super::{Result, Token};
use std::fmt;
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Type {
    Null,
    Mixed,
    Bool,
    Int,
    Float,
    Double,
    Text,
    Json,
    List(&'static Type),
}
impl Type {
    pub fn common(self, other: Self) -> Self {
        match (self, other) {
            (Self::Null, t) | (t, Self::Null) => t,
            (a, b) if a == b => a,
            (Self::Int | Self::Float | Self::Double, Self::Int | Self::Float | Self::Double) => {
                Self::Double
            }
            _ => Self::Mixed,
        }
    }
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "integer" | "int" => Ok(Self::Int),
            "bool" | "boolean" => Ok(Self::Bool),
            "real" | "float" => Ok(Self::Float),
            "double" => Ok(Self::Double),
            "json" => Ok(Self::Json),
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
    Float(f32),
    Real(f64),
    Text(String),
    Json(String),
    List(std::sync::Arc<List>),
}
#[derive(Debug, Clone, PartialEq)]
pub struct List {
    pub(crate) ty: Type,
    pub(crate) values: Vec<Value>,
}

impl List {
    pub fn as_slice(&self) -> &[Value] {
        &self.values
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::List(list) => {
                write!(f, "[")?;
                for (i, v) in list.values.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    if let Self::Text(s) = v
                        && (s.is_empty()
                            || s.eq_ignore_ascii_case("NULL")
                            || s.trim() != s
                            || s.contains([',', '[', ']', '\'', '"', '\\']))
                    {
                        write!(f, "'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))?;
                    } else {
                        write!(f, "{v}")?;
                    }
                }
                write!(f, "]")
            }
            Self::Bool(b) => write!(f, "{b}"),
            Self::Null => write!(f, "NULL"),
            Self::Int(n) => write!(f, "{n}"),
            Self::Float(n) => write!(f, "{n:?}"),
            Self::Real(n) => write!(f, "{n:?}"),
            Self::Text(s) | Self::Json(s) => write!(f, "{s}"),
        }
    }
}
impl Value {
    pub(crate) fn ty(&self) -> Type {
        match self {
            Self::Null => Type::Null,
            Self::Bool(_) => Type::Bool,
            Self::Int(_) => Type::Int,
            Self::Float(_) => Type::Float,
            Self::Real(_) => Type::Double,
            Self::Text(_) => Type::Text,
            Self::Json(_) => Type::Json,
            Self::List(list) => list.ty,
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
    pub(crate) fn compare(&self, other: &Self) -> Result<std::cmp::Ordering> {
        match (self, other) {
            (Self::Json(a), Self::Json(b)) | (Self::Text(a), Self::Text(b)) => Ok(a.cmp(b)),
            (Self::Json(a), Self::Text(b)) | (Self::Text(a), Self::Json(b)) => {
                let text = if matches!(self, Self::Text(_)) { a } else { b };
                Self::Text(text.clone()).cast(Type::Json)?;
                Ok(a.cmp(b))
            }
            (Self::List(a), Self::List(b)) if a.ty == b.ty => {
                for (l, r) in a.values.iter().zip(&b.values) {
                    let ord = match (l, r) {
                        (Self::Null, _) | (_, Self::Null) => {
                            (*l == Self::Null).cmp(&(*r == Self::Null))
                        }
                        _ => l.compare(r)?,
                    };
                    if !ord.is_eq() {
                        return Ok(ord);
                    }
                }
                Ok(a.values.len().cmp(&b.values.len()))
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
        if let (Self::Int(a), Self::Int(b)) = (&self, &r)
            && *op != Div
        {
            return match op {
                Plus => a.checked_add(*b),
                Minus => a.checked_sub(*b),
                Mul => a.checked_mul(*b),
                Mod if *b == 0 => return Ok(Self::Null),
                Mod => Some(a.wrapping_rem(*b)),
                DuckIntDiv if *b == 0 => return Err("Division by zero".into()),
                DuckIntDiv => a.checked_div(*b),
                _ => unreachable!(),
            }
            .map(Self::Int)
            .ok_or("integer overflow".into());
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

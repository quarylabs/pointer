use super::{Token, Type};

/// Only errors constructed at checked execution sites carry a numeric category.
/// Parser, binding and unsupported-feature diagnostics always convert to Other.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Other(String),
    Range(&'static str),
    Overflow(String),
    Conversion(&'static str),
    InvalidNumericText,
    DivisionByZero,
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::Other(message.into())
    }
}

impl Error {
    pub(crate) fn overflow(op: &Token, ty: Type, a: i128, b: i128) -> Self {
        let operation = match op {
            Token::Plus => "addition",
            Token::Minus => "subtraction",
            Token::Mul => "multiplication",
            Token::DuckIntDiv => {
                return Self::Overflow(format!("Overflow in division of {a} / {b}"));
            }
            _ => unreachable!(),
        };
        let width = match ty {
            Type::TinyInt => 8,
            Type::SmallInt => 16,
            Type::Int => 32,
            Type::BigInt => 64,
            Type::HugeInt => 128,
            _ => unreachable!(),
        };
        Self::Overflow(format!(
            "Overflow in {operation} of INT{width} ({a} {op} {b})!"
        ))
    }

    /// Return the class and diagnostic only for verified numeric faults.
    pub fn numeric_diagnostic(&self) -> Option<(&'static str, &str)> {
        Some(match self {
            Self::Other(_) => return None,
            Self::Range(s) => ("Out of Range Error", s),
            Self::Overflow(s) => ("Out of Range Error", s),
            Self::Conversion(s) => ("Conversion Error", s),
            Self::InvalidNumericText => ("Conversion Error", "Could not convert string"),
            Self::DivisionByZero => ("Invalid Input Error", "Division by zero"),
        })
    }

    pub(crate) fn message(self) -> String {
        match self {
            Self::Other(s) => s,
            Self::Range(s) | Self::Conversion(s) => s.into(),
            Self::Overflow(_) => "integer overflow".into(),
            Self::DivisionByZero => "Division by zero".into(),
            Self::InvalidNumericText => "invalid numeric cast".into(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::Other(s) = self {
            return f.write_str(s);
        }
        let (class, detail) = self.numeric_diagnostic().unwrap();
        write!(f, "{class}: {detail}")
    }
}

impl std::error::Error for Error {}

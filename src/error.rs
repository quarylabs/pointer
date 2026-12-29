use super::{Token, Type};

/// Only errors constructed at checked execution sites carry a numeric category.
/// Unsupported features and unclassified diagnostics always convert to Other.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Other(String),
    NoMatchingFunction,
    InvalidCodepoint,
    Range(&'static str),
    Overflow(String),
    Conversion(&'static str),
    IntegerConversion(String),
    BigNumConversion(String),
    DecimalConversion(String),
    InvalidNumericText,
    DivisionByZero,
    DecimalDivisionByZero,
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
    pub(crate) fn integer_conversion(from: Type, to: Type, value: &super::Value) -> Self {
        Self::IntegerConversion(format!(
            "Type {} with value {value} can't be cast because the value is out of range for the destination type {}",
            from.storage_name(),
            to.storage_name()
        ))
    }

    pub(crate) fn overflow(
        op: &Token,
        ty: Type,
        a: impl std::fmt::Display,
        b: impl std::fmt::Display,
    ) -> Self {
        let operation = match op {
            Token::Plus => "addition",
            Token::Minus => "subtraction",
            Token::Mul => "multiplication",
            Token::DuckIntDiv => {
                return Self::Overflow(format!("Overflow in division of {a} / {b}"));
            }
            _ => unreachable!(),
        };
        Self::Overflow(format!(
            "Overflow in {operation} of {} ({a} {op} {b})!",
            ty.storage_name()
        ))
    }

    /// Return the class and diagnostic only for verified numeric faults.
    pub fn numeric_diagnostic(&self) -> Option<(&'static str, &str)> {
        Some(match self {
            Self::NoMatchingFunction | Self::InvalidCodepoint => return None,
            Self::Other(_) => return None,
            Self::Range(s) => ("Out of Range Error", s),
            Self::Overflow(s) => ("Out of Range Error", s),
            Self::Conversion(s) => ("Conversion Error", s),
            Self::IntegerConversion(s) | Self::DecimalConversion(s) | Self::BigNumConversion(s) => {
                ("Conversion Error", s)
            }
            Self::InvalidNumericText => ("Conversion Error", "Could not convert string"),
            Self::DecimalDivisionByZero => {
                ("Invalid Input Error", "decimal_division: division by zero")
            }
            Self::DivisionByZero => ("Invalid Input Error", "Division by zero"),
        })
    }

    pub(crate) fn message(self) -> String {
        match self {
            Self::NoMatchingFunction | Self::InvalidCodepoint => self.to_string(),
            Self::Other(s) | Self::DecimalConversion(s) | Self::BigNumConversion(s) => s,
            Self::Range(s) | Self::Conversion(s) => s.into(),
            Self::Overflow(_) => "integer overflow".into(),
            Self::IntegerConversion(_) => "integer out of range".into(),
            Self::DecimalDivisionByZero => "decimal_division: division by zero".into(),
            Self::DivisionByZero => "Division by zero".into(),
            Self::InvalidNumericText => "invalid numeric cast".into(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::NoMatchingFunction = self {
            return f.write_str("Binder Error: No function matches the given argument types");
        }
        if let Self::InvalidCodepoint = self {
            return f.write_str("Invalid Input Error: Invalid UTF8 codepoint");
        }
        if let Self::Other(s) = self {
            return f.write_str(s);
        }
        let (class, detail) = self.numeric_diagnostic().unwrap();
        write!(f, "{class}: {detail}")
    }
}

impl std::error::Error for Error {}

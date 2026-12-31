#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Other(String),
    Constraint(crate::Violation),
    InvalidNumericText,
    Overflow,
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
    pub(crate) fn message(self) -> String {
        match self {
            Self::Constraint(v) => v.message(),
            Self::Other(s) => s,
            _ => self.to_string(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Other(s) => f.write_str(s),
            Self::Constraint(v) => v.fmt(f),
            Self::InvalidNumericText => f.write_str("invalid numeric cast"),
            Self::Overflow => f.write_str("integer overflow"),
        }
    }
}

impl std::error::Error for Error {}

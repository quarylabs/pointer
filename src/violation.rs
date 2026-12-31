use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Primary,
    Unique,
}

impl KeyKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Primary => "primary key",
            Self::Unique => "unique",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    Existing,
    Batch,
    Build,
    Commit,
}

#[derive(Debug)]
pub enum Violation {
    NotNull {
        table: String,
        column: String,
    },
    Duplicate {
        kind: KeyKind,
        key: Vec<(String, String)>,
        conflict: Conflict,
    },
}

impl Violation {
    // Keep the original string API stable for callers that don't request details.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::NotNull { .. } => "Constraint Error: NOT NULL constraint failed".into(),
            Self::Duplicate { kind, .. } => format!(
                "Constraint Error: Duplicate key violates {} constraint",
                kind.name()
            ),
        }
    }

    pub fn diagnostic(&self) -> (&'static str, String) {
        let detail = match self {
            Self::NotNull { table, column } => {
                format!("NOT NULL constraint failed: {table}.{column}")
            }
            Self::Duplicate {
                conflict: Conflict::Build,
                ..
            } => "Data contains duplicates on indexed column(s)".into(),
            Self::Duplicate {
                kind,
                key,
                conflict: Conflict::Existing,
            } => {
                let fields = key
                    .iter()
                    .map(|(name, value)| format!("{name}: {value}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "Duplicate key \"{fields}\" violates {} constraint.",
                    kind.name()
                )
            }
            Self::Duplicate { key, conflict, .. } => {
                let values = key
                    .iter()
                    .map(|(_, value)| value.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let detail = format!(
                    "PRIMARY KEY or UNIQUE constraint violation: duplicate key \"{values}\""
                );
                if *conflict == Conflict::Commit {
                    return (
                        "TransactionContext Error",
                        format!("Failed to commit: {detail}"),
                    );
                }
                detail
            }
        };
        ("Constraint Error", detail)
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (class, detail) = self.diagnostic();
        write!(f, "{class}: {detail}")
    }
}

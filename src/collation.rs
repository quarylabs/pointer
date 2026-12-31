use crate::{Expr, Parser, Result, Token, Type, Value};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

#[derive(
    serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord,
)]
pub(crate) enum Collation {
    Binary,
    NoCase,
    NoAccent,
    Both,
}

impl Parser {
    pub(super) fn collation(&mut self) -> Result<Collation> {
        Ok(self.named_collation()?.0)
    }

    // GROUP BY matches the spelling of the expression, not just the folding rules.
    pub(super) fn named_collation(&mut self) -> Result<(Collation, String)> {
        let mut name = String::new();
        let mut case = false;
        let mut accent = false;
        loop {
            let part = self.declared_name()?;
            name.push_str(&part);
            match part.to_ascii_lowercase().as_str() {
                "nocase" => case = true,
                "noaccent" => accent = true,
                "c" | "posix" | "binary" if !case && !accent => {
                    return Ok((Collation::Binary, name));
                }
                other => return Err(format!("unsupported collation {other}")),
            }
            if !self.eat(Token::Period) {
                break;
            }
            name.push('.');
        }
        Ok((
            match (case, accent) {
                (true, true) => Collation::Both,
                (true, false) => Collation::NoCase,
                _ => Collation::NoAccent,
            },
            name,
        ))
    }

    pub(super) fn column_type(&mut self) -> Result<Type> {
        let ty = self.ty()?;
        if self.keyword("collate") {
            self.collation()?.apply(ty)
        } else {
            Ok(ty)
        }
    }
}

impl Type {
    pub(super) fn collation(&self) -> Option<Collation> {
        if let Self::Collated(c) = self {
            Some(*c)
        } else {
            None
        }
    }
}

impl Collation {
    pub(super) fn apply(self, ty: Type) -> Result<Type> {
        match ty {
            Type::Text | Type::Collated(_) | Type::Null => Ok(Type::Collated(self)),
            _ => Err("COLLATE requires VARCHAR".into()),
        }
    }

    pub(super) fn resolve(types: impl IntoIterator<Item = Type>) -> Result<Self> {
        let mut selected = None;
        for ty in types {
            if let Some(c) = ty.collation() {
                if selected.is_some_and(|prev| prev != c) {
                    return Err("incompatible collations".into());
                }
                selected = Some(c);
            }
        }
        Ok(selected.unwrap_or(Self::Binary))
    }

    pub(super) fn bind_keys<const N: usize>(args: [&mut Expr; N], columns: &[Type]) -> Result<()> {
        let c = Self::resolve(args.iter().map(|arg| arg.ty(columns)))?;
        if c != Self::Binary {
            for arg in args {
                let input = std::mem::replace(arg, Expr::Literal(Value::Null));
                *arg = Expr::ComparisonKey(Box::new(input), c);
            }
        }
        Ok(())
    }

    // Only comparison keys are folded. Stored and projected values keep their spelling.
    pub(super) fn fold(self, s: &str) -> String {
        match self {
            Self::Binary => s.into(),
            Self::NoCase => s.chars().flat_map(char::to_lowercase).collect(),
            Self::NoAccent => s.nfd().filter(|c| !is_combining_mark(*c)).nfc().collect(),
            Self::Both => Self::NoAccent.fold(&Self::NoCase.fold(s)),
        }
    }

    pub(super) fn key(self, value: Value) -> Value {
        match value {
            Value::Text(s) if self != Self::Binary => Value::Text(self.fold(&s)),
            v => v,
        }
    }

    pub(super) fn compare(self, a: &Value, b: &Value) -> Result<std::cmp::Ordering> {
        if self != Self::Binary
            && let (Value::Text(x), Value::Text(y)) = (a, b)
        {
            return Ok(self.fold(x).cmp(&self.fold(y)));
        }
        a.compare(b)
    }
}

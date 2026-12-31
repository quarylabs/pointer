use crate::{Expr, Parser, Result, Token, Type, Value};
use std::{cell::RefCell, sync::Arc};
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

pub(super) struct Setting {
    pub name: String,
    rules: Collation,
}

impl Default for Setting {
    fn default() -> Self {
        Self {
            name: String::new(),
            rules: Collation::Binary,
        }
    }
}

impl Setting {
    pub fn parse(name: String) -> Result<Self> {
        let rules = Collation::parse(&name)?;
        Ok(Self { name, rules })
    }

    pub fn current() -> Arc<Self> {
        CURRENT.with(|s| s.borrow().clone())
    }

    // Binding and evaluation share a statement snapshot, including worker threads.
    // Never bake the default into a stored type or leak it to the next connection.
    pub fn scope<T>(self: Arc<Self>, run: impl FnOnce() -> T) -> T {
        struct Restore(Arc<Setting>);
        impl Drop for Restore {
            fn drop(&mut self) {
                CURRENT.set(self.0.clone());
            }
        }
        let _restore = Restore(CURRENT.replace(self));
        run()
    }
}

thread_local! {
    static CURRENT: RefCell<Arc<Setting>> = RefCell::default();
}

impl Parser {
    pub(super) fn collation(&mut self) -> Result<Collation> {
        Ok(self.named_collation()?.0)
    }

    // GROUP BY matches the spelling of the expression, not just the folding rules.
    pub(super) fn named_collation(&mut self) -> Result<(Collation, String)> {
        let mut name = self.declared_name()?;
        while self.eat(Token::Period) {
            name.push('.');
            name.push_str(&self.declared_name()?);
        }
        Ok((Collation::parse(&name)?, name))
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
        match self {
            Self::Collated(c) => Some(*c),
            Self::Text => CURRENT.with(|s| Some(s.borrow().rules)),
            _ => None,
        }
    }

    pub(super) fn binary_text(self) -> bool {
        self.collation() == Some(Collation::Binary)
    }
}

impl Collation {
    fn parse(name: &str) -> Result<Self> {
        let name = name.to_ascii_lowercase();
        if matches!(name.as_str(), "" | "c" | "posix" | "binary") {
            return Ok(Self::Binary);
        }
        let mut case = false;
        let mut accent = false;
        for part in name.split('.').filter(|p| !p.is_empty()) {
            match part {
                "nocase" => case = true,
                "noaccent" => accent = true,
                other => {
                    return Err(format!(
                        "Catalog Error: Collation with name {other} does not exist!"
                    ));
                }
            }
        }
        match (case, accent) {
            (true, true) => Ok(Self::Both),
            (true, false) => Ok(Self::NoCase),
            (false, true) => Ok(Self::NoAccent),
            _ => Err(format!(
                "Catalog Error: Collation with name {name} does not exist!"
            )),
        }
    }

    pub(super) fn apply(self, ty: Type) -> Result<Type> {
        match ty {
            Type::Text | Type::Collated(_) | Type::Null => Ok(Type::Collated(self)),
            _ => Err("COLLATE requires VARCHAR".into()),
        }
    }

    pub(super) fn resolve(types: impl IntoIterator<Item = Type>) -> Result<Self> {
        let mut selected = None;
        let mut text = false;
        let mut nontext = false;
        for ty in types {
            if ty == Type::Text {
                text = true;
            } else if let Type::Collated(c) = ty {
                if selected.is_some_and(|prev| prev != c) {
                    return Err("incompatible collations".into());
                }
                selected = Some(c);
            } else if ty != Type::Null {
                nontext = true;
            }
        }
        Ok(match selected {
            Some(c) => c,
            None if text && !nontext => CURRENT.with(|s| s.borrow().rules),
            None => Self::Binary,
        })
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
            Self::NoCase => s
                .chars()
                .map(|c| c.to_lowercase().next().unwrap())
                .collect(),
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

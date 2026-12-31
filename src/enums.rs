use super::{Catalog, Parser, Result, Token, Type, Value, query::Statement};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    sync::{Arc, OnceLock},
};

#[derive(serde::Serialize, serde::Deserialize, Debug, Default)]
pub(crate) struct Definition {
    labels: Vec<Arc<str>>,
    positions: BTreeMap<Arc<str>, usize>,
}

pub(crate) type Registry = HashMap<String, Arc<Definition>>;
pub(crate) type References = HashMap<String, EnumType>;

// A batch is parsed up front. Resolve names against the statement snapshot,
// including any CREATE TYPE earlier in the same batch.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
#[serde(from = "Arc<Definition>", into = "Arc<Definition>")]
pub(crate) struct EnumType(Arc<OnceLock<Arc<Definition>>>);

impl From<Arc<Definition>> for EnumType {
    fn from(def: Arc<Definition>) -> Self {
        Self(Arc::new(OnceLock::from(def)))
    }
}
impl From<EnumType> for Arc<Definition> {
    fn from(ty: EnumType) -> Self {
        ty.definition().clone()
    }
}
impl EnumType {
    pub(crate) fn is_resolved(&self) -> bool {
        self.0.get().is_some()
    }

    fn definition(&self) -> &Arc<Definition> {
        self.0.get().expect("enum resolved before execution")
    }

    pub(crate) fn convert(self, value: Value) -> Result<Value> {
        let label = match &value {
            Value::Text(s) => s.as_str(),
            Value::Enum(e) => e.label(),
            _ => return Err("expected string or enum".into()),
        };
        let Some(&index) = self.definition().positions.get(label) else {
            let message = match &value {
                Value::Enum(e) => format!(
                    "Type {} with value {label} can't be cast to the destination type {self}",
                    e.ty
                ),
                _ => format!("Could not convert string '{label}' to {self}"),
            };
            return Err(message);
        };
        Ok(Value::Enum(EnumValue { ty: self, index }))
    }
}

impl PartialEq for EnumType {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(self.definition(), other.definition())
            || self.definition().labels == other.definition().labels
    }
}

impl fmt::Display for EnumType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ENUM(")?;
        for (i, label) in self.definition().labels.iter().enumerate() {
            if i != 0 {
                f.write_str(", ")?;
            }
            write!(f, "'{}'", label.replace('\'', "''"))?;
        }
        f.write_str(")")
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq)]
pub struct EnumValue {
    pub(crate) ty: EnumType,
    index: usize,
}

impl EnumValue {
    pub fn label(&self) -> &str {
        &self.ty.definition().labels[self.index]
    }

    pub(crate) fn compare(&self, other: &Self) -> std::cmp::Ordering {
        if self.ty == other.ty {
            self.index.cmp(&other.index)
        } else {
            self.label().cmp(other.label())
        }
    }
}

impl Parser {
    fn labels(&mut self) -> Result<Arc<Definition>> {
        self.expect(Token::LParen)?;
        let mut def = Definition::default();
        if !self.eat(Token::RParen) {
            loop {
                let Some(Token::SingleQuotedString(s)) = self.tokens.next() else {
                    return Err("expected string enum label".into());
                };
                let label: Arc<str> = s.into();
                if def
                    .positions
                    .insert(label.clone(), def.labels.len())
                    .is_some()
                {
                    return Err(format!("duplicate enum label {label}"));
                }
                def.labels.push(label);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        }
        Ok(Arc::new(def))
    }

    pub(crate) fn scalar_type(&mut self, name: &str) -> Result<Type> {
        if name.eq_ignore_ascii_case("enum") {
            let def = self.labels()?;
            if def.labels.is_empty() {
                return Err("ENUM type requires at least one argument".into());
            }
            return Ok(Type::Enum(EnumType::from(def)));
        }
        Type::parse(name).or_else(|_| {
            Ok(Type::Enum(
                self.enum_refs
                    .entry(name.to_ascii_lowercase())
                    .or_default()
                    .clone(),
            ))
        })
    }

    pub(crate) fn create_enum(&mut self) -> Result<Statement> {
        let if_missing = self.keyword("if");
        if if_missing {
            self.require("not")?;
            self.require("exists")?;
        }
        let name = self.ident()?;
        if Type::parse(&name).is_ok() || name == "enum" {
            return Err("built-in type name".into());
        }
        self.require("as")?;
        self.require("enum")?;
        Ok(Statement::CreateEnum(name, self.labels()?, if_missing))
    }
}

impl Catalog {
    pub(crate) fn enum_dependencies(&self, names: Vec<String>) -> Result<Registry> {
        names
            .into_iter()
            .map(|name| {
                let def = self
                    .enums
                    .get(&name)
                    .ok_or_else(|| format!("unknown type {name}"))?;
                Ok((name, def.clone()))
            })
            .collect()
    }

    pub(crate) fn resolve_enums(&self, refs: References) -> Result<()> {
        for (name, ty) in refs {
            let def = self
                .enums
                .get(&name)
                .ok_or_else(|| format!("unsupported type {name}"))?;
            if !Arc::ptr_eq(ty.0.get_or_init(|| def.clone()), def) {
                return Err(format!(
                    "transaction conflict: type {name} changed during EXECUTE"
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn publish(base: &Registry, local: Registry, next: &mut Registry) -> Result<()> {
    for (name, old) in base {
        if local.get(name).is_some_and(|v| Arc::ptr_eq(v, old)) {
            continue;
        }
        if !next.remove(name).is_some_and(|v| Arc::ptr_eq(&v, old)) {
            return Err("transaction conflict: type changed".into());
        }
    }
    for (name, def) in local {
        if base.get(&name).is_some_and(|v| Arc::ptr_eq(v, &def)) {
            continue;
        }
        if next.insert(name, def).is_some() {
            return Err("transaction conflict: type created".into());
        }
    }
    Ok(())
}

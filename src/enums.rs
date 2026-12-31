use super::{Catalog, Parser, Result, Token, Type, Value, query::Statement};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    sync::{Arc, OnceLock},
};

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct Definition {
    labels: Vec<Arc<str>>,
    positions: BTreeMap<Arc<str>, usize>,
}

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct TypeEntry {
    pub(crate) ty: Type,
    pub(crate) source: Option<String>,
}

pub(crate) type Registry = HashMap<String, Arc<TypeEntry>>;
pub(crate) type References = HashMap<String, NamedType>;

// Batches parse up front. Bind each name against its statement's snapshot,
// then store only concrete types in the catalog (never a chain of aliases).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct NamedType(Arc<OnceLock<Arc<TypeEntry>>>);

impl NamedType {
    pub(crate) fn is_resolved(&self) -> bool {
        self.0.get().is_some()
    }
}

impl Type {
    pub(crate) fn resolved(&self) -> Result<Self> {
        match self {
            Self::Named(ty) => Ok(ty.0.get().ok_or("unresolved type")?.ty.clone()),
            _ => Ok(self.clone()),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct EnumType(Arc<Definition>);

impl EnumType {
    pub(crate) fn convert(self, value: Value) -> Result<Value> {
        let label = match &value {
            Value::Text(s) => s.as_str(),
            Value::Enum(e) => e.label(),
            _ => return Err("expected string or enum".into()),
        };
        let Some(&index) = self.0.positions.get(label) else {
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
        Arc::ptr_eq(&self.0, &other.0) || self.0.labels == other.0.labels
    }
}

impl fmt::Display for EnumType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ENUM(")?;
        for (i, label) in self.0.labels.iter().enumerate() {
            if i != 0 {
                f.write_str(", ")?;
            }
            write!(f, "'{}'", label.replace('\'', "''"))?;
        }
        f.write_str(")")
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct EnumValue {
    pub(crate) ty: EnumType,
    index: usize,
}

impl EnumValue {
    pub fn label(&self) -> &str {
        &self.ty.0.labels[self.index]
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
            return Ok(Type::Enum(EnumType(def)));
        }
        Type::parse(name).or_else(|_| {
            let slot = self.type_refs.entry(name.to_ascii_lowercase()).or_default();
            // Replayed conditional statements can prune branches using the bound type.
            Ok(match slot.0.get() {
                Some(entry) => entry.ty.clone(),
                None => Type::Named(slot.clone()),
            })
        })
    }

    pub(crate) fn create_type(&mut self) -> Result<Statement> {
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
        let ty = if self.keyword("enum") {
            Type::Enum(EnumType(self.labels()?))
        } else {
            self.ty()?
        };
        Ok(Statement::CreateType(
            name,
            TypeEntry {
                ty,
                source: self.type_refs.keys().next().cloned(),
            },
            if_missing,
        ))
    }
}

impl Catalog {
    pub(crate) fn type_dependencies(&self, names: Vec<String>) -> Result<Registry> {
        names
            .into_iter()
            .map(|name| {
                let def = self
                    .types
                    .get(&name)
                    .ok_or_else(|| format!("unknown type {name}"))?;
                Ok((name, def.clone()))
            })
            .collect()
    }

    pub(crate) fn resolve_types(&self, refs: References) -> Result<()> {
        for (name, ty) in refs {
            let def = self
                .types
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
    let committed = next.clone();
    for (name, old) in base {
        if local.get(name).is_some_and(|v| Arc::ptr_eq(v, old)) {
            continue;
        }
        if !next.remove(name).is_some_and(|v| Arc::ptr_eq(&v, old)) {
            return Err("transaction conflict: type changed".into());
        }
    }
    for (name, def) in &local {
        if base.get(name).is_some_and(|v| Arc::ptr_eq(v, def)) {
            continue;
        }
        if next.insert(name.clone(), def.clone()).is_some() {
            return Err("transaction conflict: type created".into());
        }
    }
    // An alias and its source may have changed on different connections.
    for (name, entry) in next.iter() {
        let Some(source) = &entry.source else {
            continue;
        };
        let origin = if local.get(name).is_some_and(|v| Arc::ptr_eq(v, entry)) {
            &local
        } else {
            &committed
        };
        if !origin
            .get(source)
            .zip(next.get(source))
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
        {
            return Err("transaction conflict: alias source changed".into());
        }
    }
    Ok(())
}

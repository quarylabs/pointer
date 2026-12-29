use super::{
    Expr, ListFn, Result, Type, Value,
    list::{compare_children, display_child, elements},
    query::GroupKey,
};
use std::{cmp::Ordering, collections::HashSet, fmt, sync::Arc};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Map {
    pub(crate) types: Arc<(Type, Type)>,
    pub(crate) entries: Vec<(Value, Value)>,
}

impl Type {
    // MAP([m], [m]) can reference the same nested schema on both sides.
    // Keep that sharing when resolving NULL children for table storage.
    fn shared_map_child(key: &Self, value: &Self) -> bool {
        matches!((key, value), (Self::Map(a), Self::Map(b)) if Arc::ptr_eq(a,b))
    }

    pub(super) fn map_depth(key: &Self, value: &Self) -> usize {
        let depth = key.depth();
        if Self::shared_map_child(key, value) {
            depth + 1
        } else {
            depth.max(value.depth()) + 1
        }
    }

    pub(super) fn stored_map(key: &Self, value: &Self) -> Self {
        let stored_key = key.stored();
        let stored_value = if Self::shared_map_child(key, value) {
            stored_key.clone()
        } else {
            value.stored()
        };
        Self::Map(Arc::new((stored_key, stored_value)))
    }

    pub(super) fn map(key: Type, value: Type) -> Result<Self> {
        if key == Self::Mixed || value == Self::Mixed {
            return Err("incompatible map types".into());
        }
        if Self::map_depth(&key, &value) > 64 {
            return Err("map depth limit".into());
        }
        Ok(Self::Map(Arc::new((key, value))))
    }
}

pub(super) fn bind(op: ListFn, types: &[Type]) -> Result<Type> {
    let child = |ty: &Type| {
        if *ty == Type::Null {
            Ok(Type::Null)
        } else {
            ty.child()
        }
    };
    match (op, types) {
        (ListFn::Map, []) => Type::map(Type::Null, Type::Null),
        (ListFn::Map, [keys, values]) => Type::map(child(keys)?, child(values)?),
        (ListFn::MapFromEntries, [entries]) => match child(entries)? {
            Type::Null => Type::map(Type::Null, Type::Null),
            Type::Struct(schema) => {
                let (key, value) = schema.pair_types()?;
                Type::map(key, value)
            }
            _ => Err("expected list of two-field structs".into()),
        },
        _ => Err("wrong number of arguments to map constructor".into()),
    }
}

// Combination casts apply to nested key fields, not to the map's values.
fn lookup_type(left: Type, right: Type) -> Type {
    match (left, right) {
        (Type::Bool, t) | (t, Type::Bool) if t.integer() => t,
        (Type::Float, t) | (t, Type::Float) if t.integer() => Type::Float,
        (Type::List(a), Type::List(b)) => lookup_type((*a).clone(), (*b).clone()).list(),
        (Type::Struct(a), Type::Struct(b)) => a.common(&b, lookup_type),
        (Type::Map(a), Type::Map(b)) => {
            let key = lookup_type(a.0.clone(), b.0.clone());
            let value = if Type::shared_map_child(&a.0, &a.1) && Type::shared_map_child(&b.0, &b.1)
            {
                key.clone()
            } else {
                lookup_type(a.1.clone(), b.1.clone())
            };
            if key == a.0 && value == a.1 {
                Type::Map(a)
            } else {
                Type::map(key, value).unwrap_or(Type::Mixed)
            }
        }
        (a, b) => a.common(b),
    }
}

pub(super) fn bind_lookup(args: &mut [Expr], columns: &[Type]) -> Result<Type> {
    let Type::Map(types) = args[0].ty(columns) else {
        return Err("expected map".into());
    };
    args[1].bind_integer_literal(types.0.clone());
    let needle = args[1].ty(columns);
    let key = if matches!(args[1], Expr::Literal(Value::Text(_))) && types.0 != Type::Null {
        types.0.clone()
    } else {
        lookup_type(types.0.clone(), needle.clone())
    };
    if key == Type::Mixed {
        return Err("incompatible map key".into());
    }
    if key != types.0 {
        args[0].coerce(Type::map(key.clone(), types.1.clone())?);
    }
    if key != needle {
        args[1].coerce(key);
    }
    Ok(types.1.clone())
}

pub(super) fn lookup(map: &Value, key: &Value) -> Result<Value> {
    match (map, key) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::Map(map), key) => {
            let needle = GroupKey::typed(key, map.types.0.clone());
            Ok(map
                .entries
                .iter()
                .find(|(k, _)| GroupKey::typed(k, map.types.0.clone()) == needle)
                .map_or(Value::Null, |(_, v)| v.clone()))
        }
        _ => Err("expected map".into()),
    }
}

const NULL_KEY: &str = "Map keys can not be NULL";

pub(super) fn construct(ty: Type, mut args: Vec<Value>) -> Result<Value> {
    let Type::Map(types) = ty else {
        return Err("expected map type".into());
    };
    if args.contains(&Value::Null) {
        return Ok(Value::Null);
    }
    let entries = match args.len() {
        0 => vec![],
        1 => elements(args.pop().unwrap())?
            .into_iter()
            .map(|entry| match entry {
                Value::Null => Err(NULL_KEY.into()),
                Value::Struct(s) => {
                    let [key, value] = s.values.as_slice() else {
                        return Err("expected two fields per map entry".into());
                    };
                    Ok((key.clone(), value.clone()))
                }
                _ => Err("expected struct entry".into()),
            })
            .collect::<Result<_>>()?,
        2 => {
            let values = elements(args.pop().unwrap())?;
            let keys = elements(args.pop().unwrap())?;
            if keys.len() != values.len() {
                return Err("The map key list does not align with the map value list".into());
            }
            keys.into_iter().zip(values).collect()
        }
        _ => unreachable!(),
    };
    Map::build(types, entries, false)
}

impl Map {
    pub fn entries(&self) -> &[(Value, Value)] {
        &self.entries
    }

    pub(crate) fn build(
        types: Arc<(Type, Type)>,
        entries: Vec<(Value, Value)>,
        trying: bool,
    ) -> Result<Value> {
        // Cast before checking uniqueness: distinct inputs can become the same stored key.
        let mut seen = HashSet::new();
        let cast = |v: Value, ty: &Type| {
            if trying {
                v.try_cast(ty.clone())
            } else {
                v.cast_to(ty)
            }
        };
        let mut checked = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let key = cast(key, &types.0)?;
            let invalid = if key == Value::Null {
                Some(NULL_KEY)
            } else if !seen.insert(GroupKey::typed(&key, types.0.clone())) {
                Some("Map keys must be unique")
            } else {
                None
            };
            if let Some(error) = invalid {
                return if trying {
                    Ok(Value::Null)
                } else {
                    Err(error.into())
                };
            }
            checked.push((key, cast(value, &types.1)?));
        }
        Ok(Value::Map(Arc::new(Self {
            types,
            entries: checked,
        })))
    }

    pub(crate) fn compare(&self, other: &Self) -> Result<Ordering> {
        for ((k, v), (x, y)) in self.entries.iter().zip(&other.entries) {
            let order = k.compare_promoted(x)?;
            if !order.is_eq() {
                return Ok(order);
            }
            let order = compare_children(std::slice::from_ref(v), std::slice::from_ref(y))?;
            if !order.is_eq() {
                return Ok(order);
            }
        }
        Ok(self.entries.len().cmp(&other.entries.len()))
    }
}

impl fmt::Display for Map {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("{")?;
        for (index, (key, value)) in self.entries.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            display_child(f, key)?;
            f.write_str("=")?;
            display_child(f, value)?;
        }
        f.write_str("}")
    }
}

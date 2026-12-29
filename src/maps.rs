use super::{
    List, ListFn, Result, Struct, Type, Value,
    list::{compare_children, display_child, elements},
    query::GroupKey,
    structs::Schema,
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
        (ListFn::MapEntries, [map]) => {
            let (key, value) = match map {
                Type::Map(types) => types.as_ref().clone(),
                Type::Null => (Type::Null, Type::Null),
                _ => return Err("map_entries expects a MAP".into()),
            };
            let ty = Schema::checked(
                true,
                vec![(Some("key".into()), key), (Some("value".into()), value)],
            )?
            .list();
            if ty == Type::Mixed {
                return Err("list depth limit".into());
            }
            Ok(ty)
        }
        (ListFn::MapEntries, _) => Err("map_entries expects one argument".into()),
        _ => Err("wrong number of arguments to map constructor".into()),
    }
}

pub(super) fn entries(ty: Type, map: Value) -> Result<Value> {
    let (Value::Map(map), Type::Struct(schema)) = (map, ty.child()?) else {
        return Err("invalid map_entries types".into());
    };
    let values = map
        .entries()
        .iter()
        .map(|(key, value)| {
            Value::Struct(Arc::new(Struct {
                schema: schema.clone(),
                values: vec![key.clone(), value.clone()],
            }))
        })
        .collect();
    Ok(Value::List(Arc::new(List { ty, values })))
}

const NULL_KEY: &str = "Map keys can not be NULL";

pub(super) fn construct(ty: Type, args: Vec<Value>) -> Result<Value> {
    construct_with_key_error(ty, args, |msg| msg.into())
}

pub(super) fn construct_with_key_error(
    ty: Type,
    mut args: Vec<Value>,
    key_error: fn(&'static str) -> crate::Error,
) -> Result<Value> {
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
                Value::Null => Err(key_error(NULL_KEY)),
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
    Map::build_with_key_error(types, entries, false, key_error)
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
        Self::build_with_key_error(types, entries, trying, |msg| msg.into())
    }

    fn build_with_key_error(
        types: Arc<(Type, Type)>,
        entries: Vec<(Value, Value)>,
        trying: bool,
        key_error: fn(&'static str) -> crate::Error,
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
                    Err(key_error(error))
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

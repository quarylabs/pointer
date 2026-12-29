use super::{GroupKey, Histogram};
use crate::{Map, Result, Type, Value, list::Budget};
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::Arc,
};

pub(super) fn key_type(input: Type, bounds: Type) -> Result<Type> {
    if bounds == Type::Null {
        return Err("Histogram bin list cannot be NULL".into());
    }
    let child = bounds.child()?;
    Ok(match (input, child) {
        (Type::Bool, t) | (t, Type::Bool) if t.integer() => t,
        (Type::Float, t) | (t, Type::Float) if t.integer() || matches!(t, Type::Decimal(..)) => {
            Type::Float
        }
        (a, b) => a.common(b),
    })
}

pub(super) fn cast(value: Value, ty: &Type) -> Result<Value> {
    if let Value::Bool(b) = value
        && ty.integer()
    {
        return Value::Int(i32::from(b)).cast_to(ty);
    }
    value.cast_to(ty)
}

pub(super) struct Bins {
    entries: Vec<(Value, u64)>,
    overflow: Option<(Value, u64)>,
    seen: HashMap<GroupKey, HashSet<GroupKey>>,
}

impl Histogram {
    pub(super) fn add_binned(
        &mut self,
        key: Value,
        list: Value,
        distinct: bool,
        budget: &mut Budget,
    ) -> Result<()> {
        let ty = key.ty();
        let list = match list {
            Value::List(l) if l.ty.child()? == Type::Bool && ty.integer() => {
                crate::List::convert(ty.clone().list(), Arc::unwrap_or_clone(l).values, |v| {
                    cast(v, &ty)
                })?
            }
            other => other.cast(ty.list())?,
        };
        // Only the first non-NULL observation chooses the group's boundaries.
        if matches!(self, Self::Empty) {
            let Value::List(bounds) = &list else {
                return Err("Histogram bin list cannot be NULL".into());
            };
            *self = Self::Binned(Box::new(Bins::new(bounds.values.clone(), budget)?));
        }
        let Self::Binned(bins) = self else {
            unreachable!()
        };
        if distinct {
            // DISTINCT applies to the pair, but fixed bounds only need storing once.
            let values = match bins.seen.entry(GroupKey::new(&list)) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    budget.charge(&list)?;
                    e.insert(HashSet::new())
                }
            };
            if !values.insert(GroupKey::new(&key)) {
                return Ok(());
            }
            budget.charge(&key)?;
        }
        bins.add(key, budget)
    }
}

impl Bins {
    fn new(mut keys: Vec<Value>, budget: &mut Budget) -> Result<Self> {
        if keys.contains(&Value::Null) {
            return Err("Histogram bin entry cannot be NULL".into());
        }
        keys.sort_unstable_by(|a, b| a.compare(b).expect("same typed histogram keys"));
        keys.dedup_by(|a, b| a.compare(b).is_ok_and(|o| o.is_eq()));
        for key in &keys {
            budget.charge(key)?;
            budget.charge(&Value::UBigInt(0))?;
        }
        Ok(Self {
            entries: keys.into_iter().map(|k| (k, 0)).collect(),
            overflow: None,
            seen: HashMap::new(),
        })
    }

    fn add(&mut self, key: Value, budget: &mut Budget) -> Result<()> {
        let index = self.entries.partition_point(|(bound, _)| {
            bound
                .compare(&key)
                .expect("same typed histogram keys")
                .is_lt()
        });
        if let Some((_, count)) = self.entries.get_mut(index) {
            *count += 1;
        } else if let Some((_, count)) = &mut self.overflow {
            *count += 1;
        } else if let Some(other) = other_bin(&key)? {
            budget.charge(&other)?;
            budget.charge(&Value::UBigInt(1))?;
            self.overflow = Some((other, 1));
        }
        Ok(())
    }

    pub(super) fn finish(self, types: Arc<(Type, Type)>) -> Result<Value> {
        let entries = self
            .entries
            .into_iter()
            .chain(self.overflow)
            .map(|(key, n)| (key, Value::UBigInt(n)))
            .collect();
        Map::build(types, entries, false)
    }
}

fn other_bin(key: &Value) -> Result<Option<Value>> {
    use Value::*;
    Ok(Some(match key {
        TinyInt(_) => TinyInt(i8::MAX),
        SmallInt(_) => SmallInt(i16::MAX),
        Int(_) => Int(i32::MAX),
        BigInt(_) => BigInt(i64::MAX),
        HugeInt(_) => HugeInt(i128::MAX),
        UTinyInt(_) => UTinyInt(u8::MAX),
        USmallInt(_) => USmallInt(u16::MAX),
        UInt(_) => UInt(u32::MAX),
        UBigInt(_) => UBigInt(u64::MAX),
        UHugeInt(_) => UHugeInt(u128::MAX),
        Float(_) => Float(f32::INFINITY),
        Real(_) => Real(f64::INFINITY),
        Decimal(d) => Decimal(Box::new(crate::Decimal {
            coefficient: num_bigint::BigInt::from(10).pow(d.width) - 1,
            width: d.width,
            scale: d.scale,
        })),
        Text(_) => Text(String::new()),
        Date(_) => Date(crate::Date::parse("infinity")?),
        Timestamp(_) => Timestamp(crate::Timestamp::parse("infinity")?),
        List(_) => crate::List::build(key.ty(), vec![])?,
        Struct(s) => Struct(Arc::new(crate::Struct {
            schema: s.schema.clone(),
            values: vec![Null; s.values.len()],
        })),
        Bool(_) | Map(_) | BigNum(_) | Null => return Ok(None),
    }))
}

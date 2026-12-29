use super::{Expr, GroupKey, HashSet, Result, Type, Value};
use crate::{List, Row, list::Budget};
use std::{cmp::Ordering, sync::Arc};

pub(super) enum RankNulls {
    Skip,
    Last,
}

struct Ranking {
    nulls: RankNulls,
    expr: Expr,
    ty: Type,
    keys: Vec<Vec<Value>>,
}

type Arguments = (usize, GroupKey, Option<GroupKey>, Option<i64>);

pub(super) struct Counted {
    ranking: Option<Ranking>,
    key_budget: Budget,
    count: Expr,
    better: Ordering,
    limits: Vec<usize>,
    seen: Option<HashSet<Arguments>>,
}

impl Counted {
    pub(super) fn new(
        key: Option<(Expr, RankNulls)>,
        count: Expr,
        max: bool,
        distinct: bool,
    ) -> Self {
        Self {
            key_budget: Budget::default(),
            ranking: key.map(|(expr, nulls)| Ranking {
                nulls,
                expr,
                ty: Type::Null,
                keys: vec![],
            }),
            count,
            better: if max {
                Ordering::Greater
            } else {
                Ordering::Less
            },
            limits: vec![],
            seen: distinct.then(HashSet::new),
        }
    }

    pub(super) fn bind(
        &mut self,
        names: &[(Option<String>, String)],
        columns: &[Type],
    ) -> Result<()> {
        if let Some(rank) = &mut self.ranking {
            rank.expr.bind(names, columns)?;
            rank.ty = rank.expr.ty(columns);
            if rank.ty == Type::Mixed {
                return Err("unsupported mixed ranking types".into());
            }
        }
        self.count.bind(names, columns)?;
        if !matches!(
            self.count.ty(columns),
            Type::Null
                | Type::TinyInt
                | Type::SmallInt
                | Type::Int
                | Type::BigInt
                | Type::UTinyInt
                | Type::USmallInt
                | Type::UInt
        ) && !matches!(self.count, Expr::Literal(Value::Text(_)))
        {
            return Err("expected BIGINT count for MIN/MAX".into());
        }
        Ok(())
    }

    pub(super) fn update(
        &mut self,
        group: usize,
        row: &Row,
        value: Value,
        state: &mut Value,
        ty: Type,
        budget: &mut Budget,
    ) -> Result<()> {
        let key = self
            .ranking
            .as_ref()
            .map(|rank| rank.expr.eval(row)?.cast(rank.ty))
            .transpose()?;
        let count = match self.count.eval(row)?.cast(Type::BigInt)? {
            Value::BigInt(n) => Some(n),
            Value::Null => None,
            _ => unreachable!(),
        };
        if (value == Value::Null || matches!(key, Some(Value::Null)))
            && !self
                .ranking
                .as_ref()
                .is_some_and(|rank| matches!(rank.nulls, RankNulls::Last))
        {
            return Ok(());
        }
        let value = value.cast(ty.child()?)?;
        // Only the first eligible input establishes the group's capacity.
        if *state == Value::Null {
            let name = if self.ranking.is_some() {
                "arg_min/arg_max"
            } else {
                "MIN/MAX"
            };
            let invalid = |reason: &str| format!("Invalid input for {name}: n value {reason}");
            let n = count.ok_or_else(|| invalid("cannot be NULL"))?;
            if n <= 0 {
                return Err(invalid("must be > 0").into());
            }
            if n >= 1_000_000 {
                return Err(invalid("must be < 1000000").into());
            }
            if self.limits.len() <= group {
                self.limits
                    .try_reserve(group + 1 - self.limits.len())
                    .map_err(|_| "not enough memory for MIN/MAX")?;
                self.limits.resize(group + 1, 0);
                if let Some(rank) = &mut self.ranking {
                    rank.keys
                        .try_reserve(group + 1 - rank.keys.len())
                        .map_err(|_| "not enough memory for arg_min/arg_max")?;
                    rank.keys.resize_with(group + 1, Vec::new);
                }
            }
            self.limits[group] = n as usize;
            *state = List::build(ty, vec![])?;
        }
        if let Some(seen) = &mut self.seen {
            seen.try_reserve(1)
                .map_err(|_| "not enough memory for DISTINCT")?;
            if !seen.insert((
                group,
                GroupKey::new(&value),
                key.as_ref().map(GroupKey::new),
                count,
            )) {
                return Ok(());
            }
        }
        let Value::List(list) = state else {
            unreachable!()
        };
        let mut heap = Heap {
            values: &mut Arc::make_mut(list).values,
            keys: self.ranking.as_mut().map(|rank| &mut rank.keys[group]),
            better: self.better,
        };
        let end = heap.values.len();
        if end < self.limits[group] {
            budget.charge(&value)?;
            heap.values
                .try_reserve(1)
                .map_err(|_| "not enough memory for MIN/MAX")?;
            heap.values.push(value);
            if let (Some(keys), Some(key)) = (&mut heap.keys, key) {
                self.key_budget.charge(&key)?;
                keys.try_reserve(1)
                    .map_err(|_| "not enough memory for arg_min/arg_max")?;
                keys.push(key);
            }
            heap.push(end)?;
        } else if heap.outranks(key.as_ref().unwrap_or(&value), heap.key(0))? {
            heap.pop(end - 1)?;
            budget.replace(&heap.values[end - 1], &value)?;
            heap.values[end - 1] = value;
            if let (Some(keys), Some(key)) = (&mut heap.keys, key) {
                self.key_budget.replace(&keys[end - 1], &key)?;
                keys[end - 1] = key;
            }
            heap.push(end - 1)?;
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, group: usize, state: &mut Value) -> Result<()> {
        if let Value::List(list) = state {
            let mut heap = Heap {
                values: &mut Arc::make_mut(list).values,
                keys: self.ranking.as_mut().map(|rank| &mut rank.keys[group]),
                better: self.better,
            };
            for end in (1..heap.values.len()).rev() {
                heap.pop(end)?;
            }
        }
        Ok(())
    }
}

// Plain MIN/MAX rank the output buffer itself. ARG_MIN/MAX move separate
// ranking keys in lockstep with the payloads in that same buffer.
struct Heap<'a> {
    values: &'a mut Vec<Value>,
    keys: Option<&'a mut Vec<Value>>,
    better: Ordering,
}

impl Heap<'_> {
    fn key(&self, i: usize) -> &Value {
        &self.keys.as_deref().unwrap_or(self.values)[i]
    }

    fn outranks(&self, a: &Value, b: &Value) -> Result<bool> {
        match (a, b) {
            (Value::Null, _) => Ok(false),
            (_, Value::Null) => Ok(true),
            _ => Ok(a.compare(b)? == self.better),
        }
    }

    fn swap(&mut self, i: usize, j: usize) {
        self.values.swap(i, j);
        if let Some(keys) = &mut self.keys {
            keys.swap(i, j);
        }
    }

    fn push(&mut self, mut i: usize) -> Result<()> {
        while i > 0 {
            let parent = (i - 1) / 2;
            if !self.outranks(self.key(parent), self.key(i))? {
                break;
            }
            self.swap(parent, i);
            i = parent;
        }
        Ok(())
    }

    // Match DuckDB's Linux std::pop_heap tie order: promote the right
    // child on equality, descending to a leaf before bubbling back up.
    fn pop(&mut self, end: usize) -> Result<()> {
        self.swap(0, end);
        let mut i = 0;
        while 2 * i + 1 < end {
            let mut child = 2 * i + 1;
            if child + 1 < end && !self.outranks(self.key(child + 1), self.key(child))? {
                child += 1;
            }
            self.swap(i, child);
            i = child;
        }
        self.push(i)
    }
}

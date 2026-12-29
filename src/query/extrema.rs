use super::{Expr, GroupKey, HashSet, Result, Type, Value};
use crate::{List, Row, list::Budget};
use std::{cmp::Ordering, sync::Arc};

pub(super) struct Counted {
    count: Expr,
    better: Ordering,
    limits: Vec<usize>,
    seen: Option<HashSet<(usize, GroupKey, Option<i64>)>>,
}

impl Counted {
    pub(super) fn new(count: Expr, max: bool, distinct: bool) -> Self {
        Self {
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
        let count = match self.count.eval(row)?.cast(Type::BigInt)? {
            Value::BigInt(n) => Some(n),
            Value::Null => None,
            _ => unreachable!(),
        };
        if value == Value::Null {
            return Ok(());
        }
        let value = value.cast(ty.child()?)?;
        // Only the first non-NULL input establishes the group's capacity.
        if *state == Value::Null {
            let n = count.ok_or("Invalid input for MIN/MAX: n value cannot be NULL")?;
            if n <= 0 {
                return Err("Invalid input for MIN/MAX: n value must be > 0".into());
            }
            if n >= 1_000_000 {
                return Err("Invalid input for MIN/MAX: n value must be < 1000000".into());
            }
            if self.limits.len() <= group {
                self.limits
                    .try_reserve(group + 1 - self.limits.len())
                    .map_err(|_| "not enough memory for MIN/MAX")?;
                self.limits.resize(group + 1, 0);
            }
            self.limits[group] = n as usize;
            *state = List::build(ty, vec![])?;
        }
        if let Some(seen) = &mut self.seen {
            seen.try_reserve(1)
                .map_err(|_| "not enough memory for DISTINCT")?;
            if !seen.insert((group, GroupKey::new(&value), count)) {
                return Ok(());
            }
        }
        let Value::List(list) = state else {
            unreachable!()
        };
        let heap = &mut Arc::make_mut(list).values;
        // Keep the worst retained value at the root of the output buffer.
        if heap.len() < self.limits[group] {
            budget.charge(&value)?;
            heap.try_reserve(1)
                .map_err(|_| "not enough memory for MIN/MAX")?;
            let mut i = heap.len();
            heap.push(value);
            while i > 0 {
                let parent = (i - 1) / 2;
                if heap[parent].compare(&heap[i])? != self.better {
                    break;
                }
                heap.swap(parent, i);
                i = parent;
            }
        } else if value.compare(&heap[0])? == self.better {
            budget.replace(&heap[0], &value)?;
            heap[0] = value;
            self.sift_down(heap)?;
        }
        Ok(())
    }

    fn sift_down(&self, heap: &mut [Value]) -> Result<()> {
        let mut i = 0;
        while 2 * i + 1 < heap.len() {
            let mut child = 2 * i + 1;
            if child + 1 < heap.len() && heap[child].compare(&heap[child + 1])? == self.better {
                child += 1;
            }
            if heap[i].compare(&heap[child])? != self.better {
                break;
            }
            heap.swap(i, child);
            i = child;
        }
        Ok(())
    }

    pub(super) fn finish(&self, state: &mut Value) -> Result<()> {
        if let Value::List(list) = state {
            let heap = &mut Arc::make_mut(list).values;
            for end in (1..heap.len()).rev() {
                heap.swap(0, end);
                self.sift_down(&mut heap[..end])?;
            }
        }
        Ok(())
    }
}

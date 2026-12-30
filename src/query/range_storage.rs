use super::compact::Batch;
use super::{
    Aggregate, AggregateKind, Catalog, Expr, Item, MAX_PRODUCT_ROWS, Query, Relation, Result,
    StoredTable, Table, Term, Type, Value, range_bounds,
};
use crate::{Binding, Output};
use std::sync::Arc;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct RangeColumn {
    // A masked first row can shift outside BIGINT while all visible values still fit.
    start: i128,
    step: i64,
    pub(super) len: usize,
    nulls: Arc<Vec<u64>>,
    count: usize,
    sum: i128,
}

impl RangeColumn {
    fn batch(self) -> Arc<Batch> {
        Arc::new(Batch::Range(self))
    }

    pub(super) fn value(&self, i: usize) -> Value {
        if !self.nulls.is_empty() && self.nulls[i / 64] & (1 << (i % 64)) != 0 {
            Value::Null
        } else {
            Value::BigInt((self.start + i as i128 * self.step as i128) as i64)
        }
    }

    pub(super) fn shifted(&self, delta: i64) -> Result<(Arc<Batch>, usize)> {
        // A monotone progression only needs overflow checks at its non-NULL extrema.
        let mut values = (0..self.len).filter_map(|i| match self.value(i) {
            Value::BigInt(n) => Some(n),
            _ => None,
        });
        if self.count != 0 {
            for n in [values.next(), values.next_back()].into_iter().flatten() {
                n.checked_add(delta).ok_or("integer overflow")?;
            }
        }
        let shift = if self.count == 0 {
            0
        } else {
            i128::from(delta)
        };
        let next = Self {
            start: self.start + shift,
            sum: self.sum + shift * self.count as i128,
            nulls: self.nulls.clone(),
            ..*self
        };
        Ok((next.batch(), self.len))
    }

    pub(super) fn with_nulls(&self, predicate: Option<&Expr>) -> Result<(Arc<Batch>, usize)> {
        let mut nulls = Vec::new();
        let words = self.len.div_ceil(64);
        nulls
            .try_reserve_exact(words)
            .map_err(|_| "not enough memory for range mask")?;
        nulls.extend_from_slice(&self.nulls);
        nulls.resize(words, 0);
        let mut sum = self.sum;
        let mut count = self.count;
        let mut affected = 0;
        for i in 0..self.len {
            let row = [self.value(i)];
            if let Some(filter) = predicate
                && !filter.matches_filter(&row, true)?
            {
                continue;
            }
            affected += 1;
            if let Value::BigInt(n) = row[0] {
                sum -= i128::from(n);
                count -= 1;
                nulls[i / 64] |= 1 << (i % 64);
            }
        }
        let next = Self {
            sum,
            count,
            nulls: Arc::new(nulls),
            ..*self
        };
        Ok((next.batch(), affected))
    }

    pub(super) fn reduce(&self, agg: &Aggregate) -> Result<Value> {
        // Non-null values remain distinct because the step is nonzero.
        match (&agg.kind, &agg.arg) {
            (AggregateKind::Count, Expr::Literal(Value::Int(1))) if !agg.distinct => {
                Ok(Value::BigInt(self.len as i64))
            }
            (AggregateKind::Count, Expr::Slot(0)) => Ok(Value::BigInt(self.count as i64)),
            (AggregateKind::Sum, Expr::Slot(0)) if self.count == 0 => Ok(Value::Null),
            (AggregateKind::Sum, Expr::Slot(0)) => Ok(Value::HugeInt(self.sum)),
            _ => Err("cross product limit".into()),
        }
    }
}

impl StoredTable {
    pub(super) fn range_batch(&self) -> Option<&RangeColumn> {
        match self.batch.as_deref()? {
            Batch::Range(range) => Some(range),
            _ => None,
        }
    }
}

impl Catalog {
    pub(super) fn range_ctas(&self, display: &str, q: &mut Query) -> Result<Option<StoredTable>> {
        if self.schema_only || !q.order.is_empty() || q.limit.is_some() || q.offset.is_some() {
            return Ok(None);
        }
        let [
            Term::Select {
                distinct: false,
                items,
                sources,
                filter: None,
                group: None,
                qualify: None,
            },
        ] = q.terms.as_mut_slice()
        else {
            return Ok(None);
        };
        let [from] = sources.as_mut_slice() else {
            return Ok(None);
        };
        if !from.joins.is_empty()
            || from.first.columns.len() > 1
            || !matches!(
                items.as_slice(),
                [Item::Star | Item::QualifiedStar(_) | Item::Expression(..)]
            )
        {
            return Ok(None);
        }
        let qualifier = from.first.qualifier().map(str::to_owned);
        // Scalar fallback types depend on the source column. Bind those inputs
        // after scanning, just as the ordinary query path does.
        let mut materialize = || -> Result<()> {
            for input in std::mem::take(&mut q.inputs) {
                if input.fallback_scope().is_some() {
                    q.inputs.push(input);
                } else {
                    input.materialize(self)?;
                }
            }
            Ok(())
        };
        let (column, batch) = match &mut from.first.relation {
            Relation::Range(kind, args, _) => {
                materialize()?;
                let (start, step, len) = range_bounds(*kind, args)?;
                if len <= MAX_PRODUCT_ROWS as i128 {
                    return Ok(None);
                }
                // Even an edited range must fit in one bitmap word per ordinary row limit.
                if len > MAX_PRODUCT_ROWS as i128 * 64 {
                    return Err("range limit".into());
                }
                let last = start + (len - 1) * step;
                (
                    kind.name().to_owned(),
                    RangeColumn {
                        start,
                        step: step as i64,
                        len: len as usize,
                        nulls: Arc::default(),
                        count: len as usize,
                        sum: (start + last) * len / 2,
                    }
                    .batch(),
                )
            }
            Relation::Table(name) => {
                let Some(stored) = self.tables.get(name).filter(|t| t.range_batch().is_some())
                else {
                    return Ok(None);
                };
                materialize()?;
                (
                    stored.column_names[0].clone(),
                    stored.batch.clone().unwrap(),
                )
            }
            _ => return Ok(None),
        };
        let column = from.first.columns.first().cloned().unwrap_or(column);
        let (name, batch) = match items.as_mut_slice() {
            [Item::Star] => (column, batch),
            [Item::QualifiedStar(q)] if Some(&*q) == qualifier.as_ref() => (column, batch),
            [Item::Expression(expr, alias)] => {
                let bindings = [Binding::new(qualifier, column.to_ascii_lowercase(), 0)];
                self.bind_filter(
                    &mut None,
                    std::mem::take(&mut q.inputs),
                    &bindings,
                    &[Type::BigInt],
                )?;
                expr.bind(&bindings, &[Type::BigInt])?;
                match expr {
                    Expr::Slot(0) => (alias.clone().unwrap_or(column), batch),
                    Expr::Case(case) if let Some(filter) = case.null_mask() => {
                        let Batch::Range(range) = &*batch else {
                            unreachable!()
                        };
                        (
                            alias.clone().unwrap_or_else(|| "expr0".into()),
                            range.with_nulls(Some(filter))?.0,
                        )
                    }
                    _ => return Err("range limit".into()),
                }
            }
            _ => return Err("range limit".into()),
        };
        let table = Table {
            types: vec![Type::BigInt],
            data: Output {
                names: vec![name],
                rows: vec![],
            },
        };
        let mut stored = StoredTable::new(display.into(), table, vec![(Value::Null, None)]);
        stored.install_batch(batch);
        Ok(Some(stored))
    }
}

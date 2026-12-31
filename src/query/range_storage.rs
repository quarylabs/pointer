use super::compact::Batch;
use super::{
    Aggregate, AggregateKind, Catalog, Expr, Item, MAX_PRODUCT_ROWS, Query, Relation, Result,
    StoredTable, Table, Term, Type, Value, range_bounds,
};
use crate::{Binding, Output};
use std::sync::Arc;

// Even an edited range must fit in one bitmap word per ordinary row limit.
const MAX_RANGE_ROWS: i128 = MAX_PRODUCT_ROWS as i128 * 64;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct RangeColumn {
    start: i64,
    step: i64,
    pub(super) len: usize,
    nulls: Vec<u64>,
    count: usize,
    sum: i128,
}

impl RangeColumn {
    fn progression(start: i128, step: i128, len: i128) -> Result<Arc<Batch>> {
        if len > MAX_RANGE_ROWS {
            return Err("range limit".into());
        }
        let last = start + (len - 1) * step;
        Ok(Self {
            start: start as i64,
            step: step as i64,
            len: len as usize,
            nulls: vec![],
            count: len as usize,
            sum: (start + last) * len / 2,
        }
        .batch())
    }

    fn batch(self) -> Arc<Batch> {
        Arc::new(Batch::Range(self))
    }

    pub(super) fn value(&self, i: usize) -> Value {
        if !self.nulls.is_empty() && self.nulls[i / 64] & (1 << (i % 64)) != 0 {
            Value::Null
        } else {
            Value::BigInt((self.start as i128 + i as i128 * self.step as i128) as i64)
        }
    }

    fn extend(&self, start: i128, step: i128, len: i128) -> Result<Arc<Batch>> {
        let total = self.len as i128 + len;
        if total > MAX_RANGE_ROWS
            || step != i128::from(self.step)
            || start != i128::from(self.start) + self.len as i128 * step
        {
            return Err("range limit".into());
        }
        let nulls = if self.nulls.is_empty() {
            vec![]
        } else {
            self.copy_mask(total as usize)?
        };
        let last = start + (len - 1) * step;
        Ok(Self {
            len: total as usize,
            count: self.count + len as usize,
            sum: self.sum + (start + last) * len / 2,
            nulls,
            ..*self
        }
        .batch())
    }

    fn copy_mask(&self, len: usize) -> Result<Vec<u64>> {
        let mut nulls = Vec::new();
        let words = len.div_ceil(64);
        nulls
            .try_reserve_exact(words)
            .map_err(|_| "not enough memory for range mask")?;
        nulls.extend_from_slice(&self.nulls);
        nulls.resize(words, 0);
        Ok(nulls)
    }

    pub(super) fn with_nulls(&self, predicate: Option<&Expr>) -> Result<(Arc<Batch>, usize)> {
        let nulls = self.copy_mask(self.len)?;
        let mut next = Self { nulls, ..*self };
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
                next.sum -= i128::from(n);
                next.count -= 1;
                next.nulls[i / 64] |= 1 << (i % 64);
            }
        }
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
    fn promote_range(&self, start: i128, step: i128, len: i128) -> Result<Option<Self>> {
        let rows = &self.table.data.rows;
        let total = rows.len() as i128 + len;
        if total <= MAX_PRODUCT_ROWS as i128 {
            return Ok(None);
        }
        let first = start - rows.len() as i128 * step;
        for (i, row) in rows.iter().enumerate() {
            let [Value::BigInt(n)] = row.as_slice() else {
                return Ok(None);
            };
            if i128::from(*n) != first + i as i128 * step {
                return Ok(None);
            }
        }

        // Preserve metadata without cloning the transaction's original rows.
        let batch = RangeColumn::progression(first, step, total)?;
        let table = Table {
            types: self.table.types.clone(),
            data: Output {
                names: self.column_names.clone(),
                rows: vec![],
            },
        };
        let defaults = self
            .defaults
            .iter()
            .cloned()
            .zip(self.default_sql.iter().cloned())
            .collect();
        let mut next = Self::new(self.display_name.clone(), table, defaults);
        next.install_batch(batch);
        Ok(Some(next))
    }

    pub(super) fn range_batch(&self) -> Option<&RangeColumn> {
        match self.batch.as_deref()? {
            Batch::Range(range) => Some(range),
            _ => None,
        }
    }
}

impl Query {
    fn range_projection(
        &mut self,
    ) -> Option<(
        &mut Item,
        &mut super::Source,
        &mut Box<[super::membership::Input]>,
    )> {
        if !self.ctes.is_empty()
            || !self.order.is_empty()
            || self.limit.is_some()
            || self.offset.is_some()
        {
            return None;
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
        ] = self.terms.as_mut_slice()
        else {
            return None;
        };
        let [from] = sources.as_mut_slice() else {
            return None;
        };
        if !from.joins.is_empty()
            || from.first.columns.len() > 1
            || !matches!(
                items.as_slice(),
                [Item::Star | Item::QualifiedStar(_) | Item::Expression(..)]
            )
        {
            return None;
        }
        Some((&mut items[0], &mut from.first, &mut self.inputs))
    }
}

impl Catalog {
    pub(super) fn append_range(&mut self, name: &str, q: &mut Query) -> Result<Option<Output>> {
        if self.schema_only {
            return Ok(None);
        }
        let Some(table) = self.tables.get(name) else {
            return Ok(None);
        };
        if table.range_batch().is_none()
            && (table.batch.is_some()
                || !table.dense()
                || !table.constraints.is_empty()
                || table.table.types != [Type::BigInt]
                || table.len() == 0
                || table.len() > MAX_PRODUCT_ROWS)
        {
            return Ok(None);
        }
        let Some((Item::Star, source, inputs)) = q.range_projection() else {
            return Ok(None);
        };
        let Relation::Range(kind, args, _) = &mut source.relation else {
            return Ok(None);
        };
        if inputs.iter().any(|input| input.fallback_scope().is_some())
            || (table.range_batch().is_none() && args.iter().any(Expr::is_volatile))
        {
            return Ok(None);
        }
        for input in std::mem::take(inputs) {
            input.materialize(self, self)?;
        }
        let (start, step, len) = range_bounds(*kind, args)?;
        if len != 0
            && let Some(range) = table.range_batch()
        {
            let batch = range.extend(start, step, len)?;
            let table = self.tables.get_mut(name).unwrap();
            Arc::make_mut(table).replace_range(batch);
        } else if len != 0 {
            let Some(next) = table.promote_range(start, step, len)? else {
                return Ok(None);
            };
            self.tables.insert(name.to_owned(), Arc::new(next));
        }
        Ok(Some(Output {
            names: vec!["Count".into()],
            rows: vec![vec![Value::BigInt(len as i64)]],
        }))
    }

    pub(super) fn range_ctas(&self, display: &str, q: &mut Query) -> Result<Option<StoredTable>> {
        if self.schema_only {
            return Ok(None);
        }
        let Some((item, source, inputs)) = q.range_projection() else {
            return Ok(None);
        };
        let qualifier = source.qualifier().map(str::to_owned);
        // Scalar fallback types depend on the source column. Bind those inputs
        // after scanning, just as the ordinary query path does.
        let mut materialize = || -> Result<()> {
            let mut deferred = Vec::new();
            for input in std::mem::take(inputs) {
                if input.fallback_scope().is_some() {
                    deferred.push(input);
                } else {
                    input.materialize(self, self)?;
                }
            }
            *inputs = deferred.into_boxed_slice();
            Ok(())
        };
        let (column, batch) = match &mut source.relation {
            Relation::Range(kind, args, _) => {
                materialize()?;
                let (start, step, len) = range_bounds(*kind, args)?;
                if len <= MAX_PRODUCT_ROWS as i128 {
                    return Ok(None);
                }
                (
                    kind.name().to_owned(),
                    RangeColumn::progression(start, step, len)?,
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
        let column = source.columns.first().cloned().unwrap_or(column);
        let (name, batch) = match item {
            Item::Star => (column, batch),
            Item::QualifiedStar(q) if Some(&*q) == qualifier.as_ref() => (column, batch),
            Item::Expression(expr, alias) => {
                let bindings = [Binding::new(qualifier, column.to_ascii_lowercase(), 0)];
                self.bind_filter(
                    self,
                    &mut None,
                    std::mem::take(inputs).into_vec(),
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

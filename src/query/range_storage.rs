use super::compact::Batch;
use super::{
    Aggregate, AggregateKind, Catalog, Expr, Item, MAX_PRODUCT_ROWS, Query, Relation, Result,
    StoredTable, Table, Term, Type, Value, range_bounds,
};
use crate::{Binding, Output, Token};
use std::sync::Arc;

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

    pub(super) fn with_nulls(&self, predicate: Option<&Expr>) -> Result<(Arc<Batch>, usize)> {
        let mut nulls = Vec::new();
        let words = self.len.div_ceil(64);
        nulls
            .try_reserve_exact(words)
            .map_err(|_| "not enough memory for range mask")?;
        nulls.extend_from_slice(&self.nulls);
        nulls.resize(words, 0);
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
        let (column, batch) = match &mut from.first.relation {
            Relation::Range(kind, args) => {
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
                        start: start as i64,
                        step: step as i64,
                        len: len as usize,
                        nulls: vec![],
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

    pub(super) fn filtered_range(
        &self,
        q: &mut Query,
        mut offset: usize,
        limit: Option<usize>,
    ) -> Result<Option<Table>> {
        let [
            Term::Select {
                distinct: false,
                items,
                sources,
                filter: Some(predicate),
                group: None,
                qualify: None,
            },
        ] = q.terms.as_mut_slice()
        else {
            return Ok(None);
        };
        let [from] = sources.as_slice() else {
            return Ok(None);
        };
        let source = &from.first;
        let Relation::Table(name) = &source.relation else {
            return Ok(None);
        };
        let Some(table) = self.tables.get(name) else {
            return Ok(None);
        };
        let Some(range) = table.range_batch() else {
            return Ok(None);
        };
        if !from.joins.is_empty()
            || !matches!(items.as_slice(), [Item::Star])
            || source.columns.len() > 1
        {
            return Ok(None);
        }
        let column = source
            .columns
            .first()
            .unwrap_or(&table.table.data.names[0])
            .clone();
        let bindings = [Binding::new(
            source.qualifier().map(str::to_owned),
            column.clone(),
            0,
        )];
        predicate.bind(&bindings, &[Type::BigInt])?;
        let mut rows = Vec::new();
        for index in range.candidates(predicate)? {
            if Some(rows.len()) == limit {
                break;
            }
            let row = [range.value(index)];
            if !predicate.matches_filter(&row, true)? {
                continue;
            }
            if offset > 0 {
                offset -= 1;
                continue;
            }
            if rows.len() == MAX_PRODUCT_ROWS {
                return Err("cross product limit".into());
            }
            let mut output = Vec::new();
            output
                .try_reserve_exact(1)
                .map_err(|_| "not enough memory for filtered range")?;
            output.extend(row);
            rows.try_reserve(1)
                .map_err(|_| "not enough memory for filtered range")?;
            rows.push(output);
        }
        Ok(Some(Table {
            types: vec![Type::BigInt],
            data: Output {
                names: vec![column],
                rows,
            },
        }))
    }
}

impl RangeColumn {
    // Skip only provable misses. Recheck candidates against the actual row,
    // including any NULLs from a later update.
    fn candidates(&self, predicate: &Expr) -> Result<Box<dyn Iterator<Item = usize>>> {
        if let Expr::In(membership) = predicate
            && let Some(keys) = membership.bigint_filter_keys()
        {
            let mut indices = Vec::new();
            for key in keys {
                let delta = i128::from(key) - i128::from(self.start);
                let step = i128::from(self.step);
                if delta % step == 0
                    && let Ok(index) = usize::try_from(delta / step)
                    && index < self.len
                {
                    indices
                        .try_reserve(1)
                        .map_err(|_| "not enough memory for filtered range")?;
                    indices.push(index);
                }
            }
            // Bound keys are unique but unordered. Restore source order before LIMIT.
            indices.sort_unstable();
            return Ok(Box::new(indices.into_iter()));
        }

        let mut first = 0;
        let mut stride = 1;
        if let Expr::Binary(left, op, right) = predicate {
            match (&**left, op, &**right) {
                (Expr::Slot(0), Token::Gt, Expr::Literal(Value::Int(bound))) if self.step > 0 => {
                    let skipped = (i128::from(*bound) - i128::from(self.start))
                        .div_euclid(i128::from(self.step))
                        + 1;
                    first = skipped.clamp(0, self.len as i128) as usize;
                }
                (
                    Expr::Binary(column, Token::Mod, divisor),
                    Token::Eq,
                    Expr::Literal(Value::Int(0)),
                ) if self.step.unsigned_abs() == 1
                    && matches!(**column, Expr::Slot(0))
                    && let Expr::Literal(Value::Int(n)) = **divisor
                    && n != 0 =>
                {
                    stride = n.unsigned_abs() as usize;
                    first = (-i128::from(self.start) * i128::from(self.step))
                        .rem_euclid(stride as i128) as usize;
                }
                _ => {}
            }
        }
        Ok(Box::new((first..self.len).step_by(stride)))
    }
}

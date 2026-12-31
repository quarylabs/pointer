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
}

pub(super) fn reduce(parts: &[RangeColumn], agg: &Aggregate) -> Result<Value> {
    // Parts are disjoint slices of one progression, including for DISTINCT.
    let count: usize = parts.iter().map(|part| part.count).sum();
    match (&agg.kind, &agg.arg) {
        (AggregateKind::Count, Expr::Literal(Value::Int(1))) if !agg.distinct => Ok(Value::BigInt(
            parts.iter().map(|part| part.len as i64).sum(),
        )),
        (AggregateKind::Count, Expr::Slot(0)) => Ok(Value::BigInt(count as i64)),
        (AggregateKind::Sum, Expr::Slot(0)) if count == 0 => Ok(Value::Null),
        (AggregateKind::Sum, Expr::Slot(0)) => {
            Ok(Value::HugeInt(parts.iter().map(|part| part.sum).sum()))
        }
        _ => Err("cross product limit".into()),
    }
}

impl StoredTable {
    pub(super) fn range_parts(&self) -> Option<&[RangeColumn]> {
        match self.batch.as_deref()? {
            Batch::Range(range) => Some(std::slice::from_ref(range)),
            Batch::Segments(parts) => Some(parts),
            _ => None,
        }
    }

    pub(super) fn range_batch(&self) -> Option<&RangeColumn> {
        match self.batch.as_deref()? {
            Batch::Range(range) => Some(range),
            _ => None,
        }
    }
}

impl Catalog {
    pub(super) fn range_ctas(&self, display: &str, q: &mut Query) -> Result<Option<StoredTable>> {
        if self.schema_only
            || !q.ctes.is_empty()
            || !q.order.is_empty()
            || q.limit.is_some()
            || q.offset.is_some()
        {
            return Ok(None);
        }
        if let Some((binding, [range], predicate)) = self.filtered_source(&mut q.terms)
            && let Some(parts) = range.segments(predicate)
            && parts.iter().map(|part| part.len).sum::<usize>() > MAX_PRODUCT_ROWS
        {
            predicate.bind(std::slice::from_ref(&binding), &[Type::BigInt])?;
            return Ok(Some(range_table(
                display,
                binding.name,
                Arc::new(Batch::Segments(parts)),
            )));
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
            let mut deferred = Vec::new();
            for input in std::mem::take(&mut q.inputs) {
                if input.fallback_scope().is_some() {
                    deferred.push(input);
                } else {
                    input.materialize(self, self)?;
                }
            }
            q.inputs = deferred.into_boxed_slice();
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
                let Some(stored) = self.tables.get(name).filter(|t| t.range_parts().is_some())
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
                    self,
                    &mut None,
                    std::mem::take(&mut q.inputs).into_vec(),
                    &bindings,
                    &[Type::BigInt],
                )?;
                expr.bind(&bindings, &[Type::BigInt])?;
                match expr {
                    Expr::Slot(0) => (alias.clone().unwrap_or(column), batch),
                    Expr::Case(case) if let Some(filter) = case.null_mask() => {
                        let Batch::Range(range) = &*batch else {
                            return Err("cross product limit".into());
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
        Ok(Some(range_table(display, name, batch)))
    }

    fn filtered_source<'a, 'q>(
        &'a self,
        terms: &'q mut [Term],
    ) -> Option<(Binding, &'a [RangeColumn], &'q mut Expr)> {
        let [
            Term::Select {
                distinct: false,
                items,
                sources,
                filter: Some(predicate),
                group: None,
                qualify: None,
            },
        ] = terms
        else {
            return None;
        };
        let [from] = sources.as_slice() else {
            return None;
        };
        let source = &from.first;
        let Relation::Table(name) = &source.relation else {
            return None;
        };
        let table = self.tables.get(name)?;
        let range = table.range_parts()?;
        if !from.joins.is_empty()
            || !matches!(items.as_slice(), [Item::Star])
            || source.columns.len() > 1
        {
            return None;
        }
        let column = source
            .columns
            .first()
            .unwrap_or(&table.table.data.names[0])
            .clone();
        let binding = Binding::new(source.qualifier().map(str::to_owned), column, 0);
        Some((binding, range, predicate))
    }

    pub(super) fn filtered_range(
        &self,
        terms: &mut [Term],
        mut offset: usize,
        limit: Option<usize>,
    ) -> Result<Option<Table>> {
        let Some((binding, parts, predicate)) = self.filtered_source(terms) else {
            return Ok(None);
        };
        predicate.bind(std::slice::from_ref(&binding), &[Type::BigInt])?;
        let mut rows = Vec::new();
        'scan: for range in parts {
            for index in range.candidates(predicate)? {
                if Some(rows.len()) == limit {
                    break 'scan;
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
        }
        Ok(Some(Table {
            types: vec![Type::BigInt],
            data: Output {
                names: vec![binding.name],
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

        let (first, stride) = if let Some(sample) = self.sample(predicate) {
            sample
        } else if let Expr::Binary(left, Token::Gt, right) = predicate
            && let (Expr::Slot(0), Expr::Literal(Value::Int(bound))) = (&**left, &**right)
            && self.step > 0
        {
            let skipped =
                (i128::from(*bound) - i128::from(self.start)).div_euclid(i128::from(self.step)) + 1;
            (skipped.clamp(0, self.len as i128) as usize, 1)
        } else {
            (0, 1)
        };
        Ok(Box::new((first..self.len).step_by(stride)))
    }
}

fn range_table(display: &str, name: String, batch: Arc<Batch>) -> StoredTable {
    let table = Table {
        types: vec![Type::BigInt],
        data: Output {
            names: vec![name],
            rows: vec![],
        },
    };
    let mut stored = StoredTable::new(display.into(), table, vec![(Value::Null, None)]);
    stored.install_batch(batch);
    stored
}

impl RangeColumn {
    // For a union of a regular sample and an interval, split the sample
    // around the interval so overlapping values occur only once, in scan order.
    fn segments(&self, predicate: &Expr) -> Option<Vec<Self>> {
        let Expr::Or(left, right) = predicate else {
            return None;
        };
        if !self.nulls.is_empty() || self.step.unsigned_abs() != 1 {
            return None;
        }
        let (first, stride, interval) = if let Some((first, stride)) = self.sample(left) {
            (first, stride, right)
        } else {
            let (first, stride) = self.sample(right)?;
            (first, stride, left)
        };
        let (lo, hi) = self.interval(interval)?;
        let mut parts = Vec::new();
        let mut push = |first: usize, end: usize, stride: usize| {
            if first >= end {
                return;
            }
            let len = (end - first).div_ceil(stride);
            let start = self.start + first as i64 * self.step;
            // A singleton has no second value. Its stride may be |BIGINT_MIN|,
            // which cannot be negated as i64 on a descending source.
            let step = if len == 1 {
                self.step
            } else {
                self.step * stride as i64
            };
            let last = i128::from(start) + (len - 1) as i128 * i128::from(step);
            parts.push(Self {
                start,
                step,
                len,
                nulls: Vec::new(),
                count: len,
                sum: (i128::from(start) + last) * len as i128 / 2,
            });
        };
        push(first, lo, stride);
        push(lo, hi, 1);
        push(
            first + hi.saturating_sub(first).div_ceil(stride) * stride,
            self.len,
            stride,
        );
        Some(parts)
    }

    fn integer_literal(expr: &Expr) -> Option<i64> {
        match expr {
            Expr::Literal(Value::Int(n)) => Some(i64::from(*n)),
            Expr::Literal(Value::BigInt(n)) => Some(*n),
            _ => None,
        }
    }

    fn sample(&self, expr: &Expr) -> Option<(usize, usize)> {
        if let Expr::Binary(lhs, Token::Eq, rhs) = expr
            && matches!(**rhs, Expr::Literal(Value::Int(0)))
            && let Expr::Binary(column, Token::Mod, divisor) = &**lhs
            && matches!(**column, Expr::Slot(0) | Expr::Column(..))
            && let Some(n) = Self::integer_literal(divisor)
            && n != 0
            && self.step.unsigned_abs() == 1
        {
            let stride = usize::try_from(n.unsigned_abs()).ok()?;
            let first = (-i128::from(self.start) * i128::from(self.step)).rem_euclid(stride as i128)
                as usize;
            Some((first, stride))
        } else {
            None
        }
    }

    fn interval(&self, expr: &Expr) -> Option<(usize, usize)> {
        if let Expr::And(left, right) = expr {
            let (a, b) = self.interval(left)?;
            let (c, d) = self.interval(right)?;
            let lo = a.max(c);
            return Some((lo, b.min(d).max(lo)));
        }
        let Expr::Binary(left, op, right) = expr else {
            return None;
        };
        let (Expr::Column(..), Some(n)) = (&**left, Self::integer_literal(right)) else {
            return None;
        };
        let index = (i128::from(n) - i128::from(self.start)) * i128::from(self.step);
        let (prefix, inclusive) = match op {
            Token::Gt | Token::GtEq => (self.step < 0, *op == Token::GtEq),
            Token::Lt | Token::LtEq => (self.step > 0, *op == Token::LtEq),
            _ => return None,
        };
        // The cut follows the boundary for an inclusive prefix or exclusive suffix.
        let cut = (index + i128::from(prefix == inclusive)).clamp(0, self.len as i128) as usize;
        Some(if prefix { (0, cut) } else { (cut, self.len) })
    }
}

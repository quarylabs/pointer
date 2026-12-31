// Store computed BIGINTs directly, including the integer part of a formatted
// string. No expression, source row or catalog reference survives the insert.
use super::{
    Catalog, Expr, Item, MAX_PRODUCT_ROWS, Output, Query, Relation, Result, StoredTable, Table,
    Term, Type, Value,
};
use crate::{Binding, Token};
use std::{borrow::Cow, collections::HashMap, fmt::Write, sync::Arc};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Column {
    prefix: Option<String>,
    vector: usize,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) enum Batch {
    Computed {
        vectors: Vec<Vec<i64>>,
        columns: Vec<Column>,
        len: usize,
    },
    Range(super::range_storage::RangeColumn),
    Integers(Vec<IntPage>),
}

impl Batch {
    pub(super) fn can_reduce(&self, items: &[Item]) -> bool {
        match self {
            Self::Range(_) => true,
            Self::Computed { .. } => false,
            Self::Integers(_) => items.iter().all(|item| {
                matches!(item, Item::Aggregate(agg, _) if !agg.distinct
                    && matches!(agg.kind, super::AggregateKind::Sum)
                    && matches!(agg.arg, Expr::Column(..)))
            }),
        }
    }

    pub(super) fn reduce(&self, agg: &super::Aggregate) -> Result<Value> {
        match self {
            Self::Range(range) => range.reduce(agg),
            Self::Integers(pages) if let Expr::Slot(slot) = agg.arg => Ok(Value::HugeInt(
                pages.iter().map(|page| page.sum(slot)).sum(),
            )),
            _ => Err("unsupported compact reduction".into()),
        }
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Computed { len, .. } => *len,
            Self::Range(range) => range.len,
            Self::Integers(pages) => pages.last().map_or(0, |p| p.end),
        }
    }
}

const MEMORY: &str = "not enough memory for computed rows";

// Only fold a constant offset into a BIGINT column. Leave other widths,
// coercions and potentially nullable operations to the typed evaluator.
fn shifted_column(expr: &Expr, names: &[Binding], types: &[Type]) -> Option<(usize, i64)> {
    let (column, delta) = match expr {
        Expr::Binary(left, op, right) => {
            let n = match right.as_ref() {
                Expr::Literal(Value::Int(n)) => i64::from(*n),
                Expr::Literal(Value::BigInt(n)) => *n,
                _ => return None,
            };
            let delta = match op {
                Token::Plus => n,
                Token::Minus => n.checked_neg()?,
                _ => return None,
            };
            (left.as_ref(), delta)
        }
        _ => (expr, 0),
    };
    let Expr::Column(qualifier, name) = column else {
        return None;
    };
    let (_, slot) = Binding::lookup(names, qualifier, name).ok()??;
    (types[slot] == Type::BigInt).then_some((slot, delta))
}

// Each page carries its own origin, including across append boundaries and restarts.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct IntPage {
    first: Vec<i32>,
    step: i64,
    start: usize,
    end: usize,
}

impl IntPage {
    fn value(&self, slot: usize, index: usize) -> i32 {
        (i64::from(self.first[slot]) + self.step * (index - self.start) as i64) as i32
    }

    fn sum(&self, slot: usize) -> i128 {
        (i128::from(self.first[slot]) + i128::from(self.value(slot, self.end - 1)))
            * (self.end - self.start) as i128
            / 2
    }
}

impl StoredTable {
    pub(super) fn int_pages(&self) -> Option<&[IntPage]> {
        match self.batch.as_deref()? {
            Batch::Integers(pages) => Some(pages),
            _ => None,
        }
    }

    fn pages_mut(&mut self) -> &mut Vec<IntPage> {
        let batch = self
            .batch
            .get_or_insert_with(|| Arc::new(Batch::Integers(vec![])));
        let Batch::Integers(pages) = Arc::make_mut(batch) else {
            unreachable!()
        };
        pages
    }

    fn append_run(&mut self, start: i128, step: i128, len: i128, offsets: &[i128]) -> Result<()> {
        // All projections are monotone. Validate both endpoints before appending.
        let last = start + (len - 1) * step;
        for delta in offsets {
            for x in [start, last] {
                i32::try_from(x + delta).map_err(|_| "integer out of range")?;
            }
        }
        let size = super::storage::page_rows(offsets.len());
        let base = self.len();
        self.extend_run_ids(len as usize)?;
        let pages = self.pages_mut();
        for i in (0..len as usize).step_by(size) {
            let x = start + i as i128 * step;
            pages.push(IntPage {
                first: offsets.iter().map(|d| (x + d) as i32).collect(),
                step: step as i64,
                start: base + i,
                end: base + (i + size).min(len as usize),
            });
        }
        Ok(())
    }

    // With the snapshot IDs and revisions intact, the remaining pages are pure appends.
    pub(super) fn merge_runs(&mut self, base: &Self, local: &Self) -> Result<()> {
        let pages = local.int_pages().unwrap();
        let mut start = self.len();
        self.extend_run_ids(local.len() - base.len())?;
        let tail = &pages[pages.partition_point(|p| p.end <= base.len())..];
        for page in tail {
            let end = start + (page.end - page.start);
            self.pages_mut().push(IntPage {
                start,
                end,
                ..page.clone()
            });
            start = end;
        }
        Ok(())
    }

    pub(super) fn drop_int_column(&mut self, slot: usize) {
        for page in self.pages_mut() {
            page.first.remove(slot);
        }
    }
}

pub(super) enum CompactInsert {
    Computed(Arc<Batch>),
    Run(Vec<i128>),
}

impl CompactInsert {
    pub(super) fn execute(self, dest: &mut Arc<StoredTable>, mut q: Query) -> Result<Output> {
        let count = match self {
            Self::Computed(batch) => {
                let len = batch.len();
                Arc::get_mut(dest).unwrap().install_batch(batch);
                len
            }
            Self::Run(offsets) => {
                let Term::Select { sources, .. } = &mut q.terms[0] else {
                    unreachable!()
                };
                let Relation::Range(kind, args, ..) = &mut sources[0].first.relation else {
                    unreachable!()
                };
                let (start, step, len) = super::range_bounds(*kind, args)?;
                if len > MAX_PRODUCT_ROWS as i128 {
                    return Err("range limit".into());
                }
                if len > 0 {
                    Arc::make_mut(dest).append_run(start, step, len, &offsets)?;
                }
                len as usize
            }
        };
        Ok(Output {
            names: vec!["Count".into()],
            rows: vec![vec![Value::BigInt(count as i64)]],
        })
    }
}

impl Catalog {
    pub(super) fn compact_insert(&self, target: &str, q: &Query) -> Result<Option<CompactInsert>> {
        let [
            Term::Select {
                distinct: false,
                items,
                sources,
                filter: None,
                group: None,
                qualify: None,
            },
        ] = q.terms.as_slice()
        else {
            return Ok(None);
        };
        let [from] = sources.as_slice() else {
            return Ok(None);
        };
        if self.schema_only
            || !q.order.is_empty()
            || q.limit.is_some()
            || q.offset.is_some()
            || !from.joins.is_empty()
        {
            return Ok(None);
        }
        let Some(dest) = self.tables.get(target) else {
            return Ok(None);
        };
        if !dest.constraints.is_empty() || items.len() != dest.table.types.len() {
            return Ok(None);
        }
        let source = &from.first;
        let qualifier = source.qualifier().map(str::to_owned);
        if let Relation::Range(kind, ..) = &source.relation {
            if !q.inputs.is_empty()
                || source.columns.len() > 1
                || !dest.table.data.rows.is_empty()
                || dest.table.types.iter().any(|t| *t != Type::Int)
            {
                return Ok(None);
            }
            let name = source
                .columns
                .first()
                .cloned()
                .unwrap_or_else(|| kind.name().into());
            let names = [Binding::new(qualifier, name, 0)];
            let mut offsets = Vec::new();
            for item in items {
                let Item::Expression(expr, _) = item else {
                    return Ok(None);
                };
                let Some((_, delta)) = shifted_column(expr, &names, &[Type::BigInt]) else {
                    return Ok(None);
                };
                offsets.push(i128::from(delta));
            }
            return Ok(Some(CompactInsert::Run(offsets)));
        }
        let Relation::Table(name) = &source.relation else {
            return Ok(None);
        };
        let Some(source) = self.tables.get(name) else {
            return Ok(None);
        };
        let rows = &source.table.data.rows;
        if !from.first.columns.is_empty()
            || source.batch.is_some()
            || rows.is_empty()
            || rows.len() > MAX_PRODUCT_ROWS
            || dest.batch.is_some()
            || !dest.dense()
            || !dest.table.types.contains(&Type::Text)
            || Arc::strong_count(dest) != 1
        {
            return Ok(None);
        }

        let names = source.bindings(from.first.qualifier().unwrap());
        let mut columns = Vec::new();
        let mut computed = HashMap::new();
        let mut vectors = Vec::new();
        for (item, ty) in items.iter().zip(&dest.table.types) {
            let Item::Expression(expr, _) = item else {
                return Ok(None);
            };
            let (number, prefix) = match (expr, ty) {
                (Expr::Concat(args), Type::Text) => {
                    let [Expr::Literal(Value::Text(prefix)), number] = args.as_slice() else {
                        return Ok(None);
                    };
                    (number, Some(prefix.clone()))
                }
                (expr, Type::BigInt) => (expr, None),
                _ => return Ok(None),
            };
            let Some(key @ (slot, delta)) = shifted_column(number, &names, &source.table.types)
            else {
                return Ok(None);
            };
            // The same expression can feed both a numeric and a text column.
            let vector = if let Some(&index) = computed.get(&key) {
                index
            } else {
                let mut numbers = Vec::new();
                numbers.try_reserve_exact(rows.len()).map_err(|_| MEMORY)?;
                for row in rows {
                    // Discard the whole batch on NULL or overflow. The normal path
                    // preserves CONCAT's NULL handling and the first SQL error.
                    let Value::BigInt(n) = row[slot] else {
                        return Ok(None);
                    };
                    let Some(n) = n.checked_add(delta) else {
                        return Ok(None);
                    };
                    numbers.push(n);
                }
                let index = vectors.len();
                computed.insert(key, index);
                vectors.push(numbers);
                index
            };
            columns.push(Column { prefix, vector });
        }
        Ok(Some(CompactInsert::Computed(Arc::new(Batch::Computed {
            columns,
            vectors,
            len: rows.len(),
        }))))
    }
}

impl StoredTable {
    pub(super) fn len(&self) -> usize {
        self.table.data.rows.len() + self.batch.as_ref().map_or(0, |b| b.len())
    }

    pub(super) fn page(&self, offset: usize, count: usize) -> Result<Table> {
        let mut data = Output {
            names: self.table.data.names.clone(),
            rows: vec![],
        };
        let end = offset.saturating_add(count).min(self.len());
        data.rows
            .try_reserve_exact(end.saturating_sub(offset))
            .map_err(|_| MEMORY)?;
        let base = &self.table.data.rows;
        for index in offset..end {
            let mut row = Vec::new();
            row.try_reserve_exact(self.table.types.len())
                .map_err(|_| MEMORY)?;
            if let Some(original) = base.get(index) {
                for value in original {
                    row.push(match value {
                        Value::Text(s) => {
                            let mut text = String::new();
                            text.try_reserve_exact(s.len()).map_err(|_| MEMORY)?;
                            text.push_str(s);
                            Value::Text(text)
                        }
                        other => other.clone(),
                    });
                }
            } else {
                let offset = index - base.len();
                match self.batch.as_deref().unwrap() {
                    Batch::Integers(pages) => {
                        let page = &pages[pages.partition_point(|p| p.end <= offset)];
                        row.extend(
                            (0..page.first.len()).map(|slot| Value::Int(page.value(slot, offset))),
                        );
                    }
                    Batch::Range(range) => row.push(range.value(offset)),
                    Batch::Computed {
                        columns, vectors, ..
                    } => {
                        for column in columns {
                            let n = vectors[column.vector][offset];
                            row.push(if let Some(prefix) = &column.prefix {
                                let mut text = String::new();
                                text.try_reserve_exact(prefix.len() + 20)
                                    .map_err(|_| MEMORY)?;
                                text.push_str(prefix);
                                write!(text, "{n}").unwrap();
                                Value::Text(text)
                            } else {
                                Value::BigInt(n)
                            });
                        }
                    }
                }
            }
            data.rows.push(row);
        }
        Ok(Table {
            types: self.table.types.clone(),
            data,
        })
    }

    pub(super) fn scan_table(&self, schema_only: bool) -> Result<Cow<'_, Table>> {
        if !schema_only && self.batch.is_some() {
            if self.len() > MAX_PRODUCT_ROWS {
                return Err("cross product limit".into());
            }
            return Ok(Cow::Owned(self.page(0, self.len())?));
        }
        Ok(Cow::Borrowed(&self.table))
    }

    pub(super) fn expand(&mut self, additional: usize) -> Result<()> {
        if let Some(batch) = &self.batch {
            if matches!(**batch, Batch::Range(_)) {
                return Err("cross product limit".into());
            }
            let tail = self.page(self.table.data.rows.len(), batch.len())?;
            self.table
                .data
                .rows
                .try_reserve_exact(batch.len().saturating_add(additional))
                .map_err(|_| MEMORY)?;
            self.table.data.rows.extend(tail.data.rows);
            self.batch = None;
        }
        Ok(())
    }
}

#[test]
fn rejected_writes_preserve_compact_storage() {
    let mut db = crate::Session::default();
    db.execute(
        "create table s as select i from range(3) r(i);
                create table t(i bigint, v varchar);
                insert into t select i, concat('n', i) from s",
    )
    .unwrap();
    for sql in [
        "insert into t values ('bad','text')",
        "update t set missing=2",
        "alter table t drop column missing",
    ] {
        assert!(db.execute_one(sql).is_err());
        assert!(db.committed.lock().unwrap().tables["t"].batch.is_some());
        assert_eq!(
            db.execute_one("select * from t limit 1 offset 2")
                .unwrap()
                .rows,
            [vec![Value::BigInt(2), Value::Text("n2".into())]]
        );
    }
}

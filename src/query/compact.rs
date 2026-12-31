// Store computed BIGINTs directly, including the integer part of a formatted
// string. No expression, source row or catalog reference survives the insert.
use super::{
    Aggregate, AggregateKind, Catalog, Expr, Item, MAX_PRODUCT_ROWS, Output, Query, Reduction,
    Relation, Result, StoredTable, Table, Term, Type, Value,
};
use crate::{Binding, Token};
use std::{borrow::Cow, collections::HashMap, fmt::Write, sync::Arc};

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Column {
    prefix: Option<String>,
    vector: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) enum Batch {
    Computed {
        vectors: Vec<Vec<i64>>,
        columns: Vec<Column>,
        len: usize,
    },
    // A whole number of additional copies of the immutable stored prefix.
    Repeat {
        len: usize,
    },
}

impl Batch {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Computed { len, .. } | Self::Repeat { len } => *len,
        }
    }
}

// Drop partial pages before allocating an owned error at the memory limit.
type PageResult<T> = std::result::Result<T, &'static str>;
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

impl Catalog {
    pub(super) fn compact_insert(&mut self, target: &str, q: &Query) -> Result<Option<Output>> {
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
        let Relation::Table(name) = &from.first.relation else {
            return Ok(None);
        };
        let (Some(source), Some(dest)) = (self.tables.get(name), self.tables.get(target)) else {
            return Ok(None);
        };
        let rows = &source.table.data.rows;
        if self.schema_only
            || !q.order.is_empty()
            || q.limit.is_some()
            || q.offset.is_some()
            || !from.joins.is_empty()
            || !from.first.columns.is_empty()
            || source.batch.is_some()
            || rows.is_empty()
            || rows.len() > MAX_PRODUCT_ROWS
            || dest.batch.is_some()
            || !dest.constraints.is_empty()
            || !dest.dense()
            || !dest.table.types.contains(&Type::Text)
            || Arc::strong_count(dest) != 1
            || items.len() != dest.table.types.len()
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
        let len = rows.len();
        let result = Output {
            names: vec!["Count".into()],
            rows: vec![vec![Value::BigInt(len as i64)]],
        };
        let batch = Arc::new(Batch::Computed {
            columns,
            vectors,
            len,
        });
        let dest = Arc::get_mut(self.tables.get_mut(target).unwrap()).unwrap();
        dest.install_batch(batch);
        Ok(Some(result))
    }
}

impl StoredTable {
    pub(super) fn len(&self) -> usize {
        self.table.data.rows.len() + self.batch.as_ref().map_or(0, |b| b.len())
    }

    pub(super) fn repeated(&self) -> bool {
        matches!(self.batch.as_deref(), Some(Batch::Repeat { .. }))
    }

    pub(super) fn page(&self, offset: usize, count: usize) -> PageResult<Table> {
        let types = self.table.types.clone();
        let mut data = Output {
            names: self.table.data.names.clone(),
            rows: vec![],
        };
        let end = offset.saturating_add(count).min(self.len());
        data.rows
            .try_reserve_exact(end.saturating_sub(offset))
            .map_err(|_| MEMORY)?;
        let base = &self.table.data.rows;
        let repeated = self.repeated();
        for index in offset..end {
            let index = if repeated { index % base.len() } else { index };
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
                let Batch::Computed {
                    columns, vectors, ..
                } = self.batch.as_deref().unwrap()
                else {
                    unreachable!()
                };
                for column in columns {
                    let n = vectors[column.vector][index - base.len()];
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
            data.rows.push(row);
        }
        Ok(Table { types, data })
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

    pub(super) fn expand(&mut self, additional: usize) -> PageResult<()> {
        if let Some(batch) = &self.batch {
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

impl Aggregate {
    pub(super) fn reduce_period(
        &self,
        rows: &[crate::Row],
        columns: &[Type],
        len: usize,
    ) -> Option<Value> {
        if self.filter.is_none()
            && let (AggregateKind::Sum, Expr::Slot(i)) = (&self.kind, &self.arg)
            && columns[*i] == Type::Double
        {
            // Rounding depends on the running total across period boundaries.
            let mut sum = None;
            for row in rows.iter().cycle().take(len) {
                match row[*i] {
                    Value::Null => continue,
                    Value::Real(x) => sum = Some(sum.map_or(x, |s: f64| s + x)),
                    _ => return None,
                }
            }
            return Some(sum.map_or(Value::Null, Value::Real));
        }
        let value = self.reduce(rows, columns)?;
        let copies = len / rows.len();
        Some(match (&self.kind, value) {
            (AggregateKind::Count, Value::BigInt(n)) => Value::BigInt(n * copies as i64),
            (AggregateKind::Sum, Value::HugeInt(n)) => Value::HugeInt(n * copies as i128),
            (_, Value::Null) => Value::Null,
            (
                AggregateKind::Min
                | AggregateKind::Max
                | AggregateKind::Reduce(Reduction::Avg { .. }),
                value,
            ) => value,
            _ => return None,
        })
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

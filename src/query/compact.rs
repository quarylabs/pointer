// Store computed BIGINTs directly, including the integer part of a formatted
// string. No expression, source row or catalog reference survives the insert.
use super::{
    Catalog, Expr, Item, MAX_PRODUCT_ROWS, Output, Query, Relation, Result, StoredTable, Table,
    Term, Type, Value,
};
use crate::{Binding, Token};
use std::{borrow::Cow, collections::HashMap, fmt::Write, sync::Arc};

mod checkpoint;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Column {
    prefix: Option<String>,
    vector: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Batch {
    body: Body,
    pub(super) len: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Body {
    Computed {
        vectors: Vec<Vec<i64>>,
        columns: Vec<Column>,
    },
    #[serde(skip)]
    Sealed(checkpoint::Sealed),
}

impl Column {
    fn render(&self, n: i64) -> Result<Value> {
        if let Some(prefix) = &self.prefix {
            let mut text = String::new();
            text.try_reserve_exact(prefix.len() + 20)
                .map_err(|_| MEMORY)?;
            text.push_str(prefix);
            write!(text, "{n}").unwrap();
            Ok(Value::Text(text))
        } else {
            Ok(Value::BigInt(n))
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
        let sealed = match source.batch.as_deref().map(|b| &b.body) {
            Some(Body::Computed { .. }) => return Ok(None),
            Some(Body::Sealed(s)) => Some(s),
            None => None,
        };
        let len = source.len();
        if self.schema_only
            || !q.order.is_empty()
            || q.limit.is_some()
            || q.offset.is_some()
            || !from.joins.is_empty()
            || !from.first.columns.is_empty()
            || len == 0
            || len > MAX_PRODUCT_ROWS
            || dest
                .batch
                .as_ref()
                .is_some_and(|b| !matches!(&b.body,Body::Sealed(s) if !s.has_computed_tail()))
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
                numbers.try_reserve_exact(len).map_err(|_| MEMORY)?;
                let values = (0..len).map(|i| match sealed {
                    Some(s) => s.value(i, slot),
                    None => Ok(source.table.data.rows[i][slot].clone()),
                });
                for value in values {
                    // Discard the whole batch on NULL or overflow. The normal path
                    // preserves CONCAT's NULL handling and the first SQL error.
                    let Value::BigInt(n) = value? else {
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
        let result = Output {
            names: vec!["Count".into()],
            rows: vec![vec![Value::BigInt(len as i64)]],
        };
        let batch = Arc::new(Batch {
            body: Body::Computed { columns, vectors },
            len,
        });
        let dest = Arc::get_mut(self.tables.get_mut(target).unwrap()).unwrap();
        dest.expand(0)?;
        dest.install_batch(batch);
        Ok(Some(result))
    }
}

fn copy_value(value: &Value) -> Result<Value> {
    Ok(match value {
        Value::Text(s) => {
            let mut text = String::new();
            text.try_reserve_exact(s.len()).map_err(|_| MEMORY)?;
            text.push_str(s);
            Value::Text(text)
        }
        other => other.clone(),
    })
}

impl StoredTable {
    pub(super) fn len(&self) -> usize {
        self.table.data.rows.len() + self.batch.as_ref().map_or(0, |b| b.len)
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
                    row.push(copy_value(value)?);
                }
            } else {
                let batch = self.batch.as_ref().unwrap();
                let i = index - base.len();
                match &batch.body {
                    Body::Computed { columns, vectors } => {
                        for column in columns {
                            row.push(column.render(vectors[column.vector][i])?);
                        }
                    }
                    Body::Sealed(sealed) => {
                        for slot in 0..self.table.types.len() {
                            row.push(sealed.value(i, slot)?);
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
            let tail = self.page(self.table.data.rows.len(), batch.len)?;
            self.table
                .data
                .rows
                .try_reserve_exact(batch.len.saturating_add(additional))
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

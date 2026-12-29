use super::{Batch, Body, Catalog, Column, MEMORY, Result, StoredTable, Type, Value};
use std::sync::Arc;

// A 256 KiB block minus its header holds 32,767 eight-byte values.
const RAW: usize = 32767;
const GROUP: usize = 122880;

fn buffer<T>(n: usize) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| MEMORY)?;
    Ok(v)
}

pub(super) struct Segments(Vec<Block>);
struct Block {
    start: usize,
    data: Data,
}

enum Data {
    Values(Vec<Value>),
    Numbers {
        numbers: Numbers,
        nulls: Vec<bool>,
        narrow: bool,
    },
}

enum Numbers {
    Raw(Vec<i64>),
    Packed {
        base: i64,
        width: usize,
        bits: Vec<u64>,
    },
}

impl Numbers {
    fn encode(values: &[i64], base: i64, width: usize) -> Result<Self> {
        // One guard word lets a read span two words at the end of a block.
        let mut bits = buffer((values.len() * width).div_ceil(64) + 1)?;
        bits.resize((values.len() * width).div_ceil(64) + 1, 0u64);
        for (i, x) in values.iter().enumerate() {
            let delta = (x.wrapping_sub(base) as u64) & ((1u64 << width) - 1);
            let pos = i * width;
            let shift = pos % 64;
            bits[pos / 64] |= delta << shift;
            if shift + width > 64 {
                bits[pos / 64 + 1] |= delta >> (64 - shift);
            }
        }
        Ok(Self::Packed { base, width, bits })
    }

    fn number(&self, i: usize) -> i64 {
        match self {
            Self::Raw(v) => v[i],
            Self::Packed { base, width, bits } => {
                if *width == 0 {
                    return *base;
                }
                let pos = i * width;
                let pair = bits[pos / 64] as u128 | ((bits[pos / 64 + 1] as u128) << 64);
                base.wrapping_add(((pair >> (pos % 64)) & ((1u128 << width) - 1)) as i64)
            }
        }
    }
}

impl Segments {
    fn build(len: usize, ty: Type, raw: bool, at: impl Fn(usize) -> Result<Value>) -> Result<Self> {
        let mut blocks = buffer(len.div_ceil(RAW) + len.div_ceil(GROUP))?;
        let mut start = 0;
        while start < len {
            let group_end = ((start / GROUP + 1) * GROUP).min(len);
            let mut end = (start + RAW).min(group_end);
            let data = if matches!(ty, Type::BigInt | Type::Int) {
                let mut values = buffer(if raw { end - start } else { group_end - start })?;
                let mut nulls = buffer(values.capacity())?;
                let mut min = i64::MAX;
                let mut max = i64::MIN;
                for i in start..if raw { end } else { group_end } {
                    let n = match at(i)? {
                        Value::Int(n) => i64::from(n),
                        Value::BigInt(n) => n,
                        Value::Null => {
                            values.push(0);
                            nulls.push(true);
                            continue;
                        }
                        _ => return Err("invalid integer checkpoint column".into()),
                    };
                    min = min.min(n);
                    max = max.max(n);
                    values.push(n);
                    nulls.push(false);
                }
                let width = 64 - (max.wrapping_sub(min) as u64).leading_zeros() as usize;
                let numbers =
                    if !raw && min <= max && width < 64 && values.len() * width <= RAW * 64 {
                        end = group_end;
                        Numbers::encode(&values, min, width)?
                    } else {
                        values.truncate(end - start);
                        values.shrink_to_fit();
                        nulls.truncate(end - start);
                        Numbers::Raw(values)
                    };
                if !nulls.contains(&true) {
                    nulls = Vec::new();
                }
                Data::Numbers {
                    numbers,
                    nulls,
                    narrow: ty == Type::Int,
                }
            } else {
                let mut values = buffer(end - start)?;
                for i in start..end {
                    values.push(at(i)?);
                }
                Data::Values(values)
            };
            blocks.push(Block { start, data });
            start = end;
        }
        Ok(Self(blocks))
    }

    fn get(&self, index: usize) -> Result<Value> {
        let block = &self.0[self.0.partition_point(|b| b.start <= index) - 1];
        let i = index - block.start;
        Ok(match &block.data {
            Data::Values(v) => return super::copy_value(&v[i]),
            Data::Numbers {
                numbers,
                nulls,
                narrow,
            } => {
                if !nulls.is_empty() && nulls[i] {
                    Value::Null
                } else if *narrow {
                    Value::Int(numbers.number(i) as i32)
                } else {
                    Value::BigInt(numbers.number(i))
                }
            }
        })
    }
}

pub(super) struct Sealed {
    columns: Vec<Segments>,
    prefix: usize,
    // Keep the shared numeric vectors behind formatted strings compact.
    computed: Vec<Segments>,
    projections: Vec<Column>,
}

impl Sealed {
    pub(super) fn has_computed_tail(&self) -> bool {
        !self.computed.is_empty()
    }

    pub(super) fn value(&self, index: usize, slot: usize) -> Result<Value> {
        if index < self.prefix {
            return self.columns[slot].get(index);
        }
        let c = &self.projections[slot];
        let Value::BigInt(n) = self.computed[c.vector].get(index - self.prefix)? else {
            unreachable!()
        };
        c.render(n)
    }
}

impl StoredTable {
    fn seal(&self, raw: bool) -> Result<Self> {
        let rows = &self.table.data.rows;
        let mut columns = buffer(self.table.types.len())?;
        for (i, &ty) in self.table.types.iter().enumerate() {
            columns.push(Segments::build(rows.len(), ty, raw, |j| {
                super::copy_value(&rows[j][i])
            })?);
        }
        let mut computed = vec![];
        let mut projections = vec![];
        if let Some(batch) = &self.batch {
            let Body::Computed { columns, vectors } = &batch.body else {
                unreachable!()
            };
            projections = columns.clone();
            for v in vectors {
                computed.push(Segments::build(v.len(), Type::BigInt, raw, |j| {
                    Ok(Value::BigInt(v[j]))
                })?);
            }
        }
        let batch = Batch {
            len: self.len(),
            body: Body::Sealed(Sealed {
                columns,
                prefix: rows.len(),
                computed,
                projections,
            }),
        };
        Ok(self.with_checkpoint(Arc::new(batch)))
    }
}

impl Catalog {
    pub(crate) fn checkpoint_memory(&mut self) -> Result<()> {
        let mut staged = self.tables.clone();
        for table in staged.values_mut() {
            if table.len() != 0
                && !matches!(
                    table.batch.as_deref().map(|b| &b.body),
                    Some(Body::Sealed(_))
                )
            {
                *table = Arc::new(table.seal(self.raw_checkpoint)?);
            }
        }
        self.tables = staged;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Session, Value::*};

    #[test]
    fn checkpoint_owns_physical_blocks_and_reads_across_boundaries() {
        let mut db = Session::default();
        db.execute(
            "create table packed as select i from range(100001) r(i);
                    checkpoint; create table raw as select * from packed",
        )
        .unwrap();
        db.connect()
            .execute_one("set force_compression='uncompressed'")
            .unwrap();
        db.execute("checkpoint; reset force_compression; checkpoint")
            .unwrap();
        {
            let catalog = db.committed.lock().unwrap();
            for name in ["raw", "packed"] {
                let table = &catalog.tables[name];
                assert!(table.table.data.rows.is_empty());
                let Body::Sealed(s) = &table.batch.as_ref().unwrap().body else {
                    panic!()
                };
                let blocks = &s.columns[0].0;
                if name == "raw" {
                    let layout = blocks
                        .iter()
                        .map(|b| {
                            let Data::Numbers {
                                numbers: Numbers::Raw(v),
                                ..
                            } = &b.data
                            else {
                                panic!()
                            };
                            (b.start, v.len())
                        })
                        .collect::<Vec<_>>();
                    assert_eq!(
                        layout,
                        [(0, 32767), (32767, 32767), (65534, 32767), (98301, 1700)]
                    );
                } else {
                    assert_eq!(blocks.len(), 1);
                    assert!(matches!(
                        &blocks[0].data,
                        Data::Numbers {
                            numbers: Numbers::Packed { width: 17, .. },
                            ..
                        }
                    ));
                }
            }
        }
        for name in ["packed", "raw"] {
            assert_eq!(
                db.execute_one(&format!("select * from {name} limit 5 offset 98300"))
                    .unwrap()
                    .rows,
                (98300..98305).map(|i| vec![BigInt(i)]).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn rejected_checkpoint_keeps_original_catalog() {
        let mut db = Session::default();
        db.execute("create table a as select 1 as i; create table b as select 'text' as i")
            .unwrap();
        let mut catalog = db.committed.lock().unwrap();
        Arc::make_mut(catalog.tables.get_mut("b").unwrap())
            .table
            .types[0] = Type::Int;
        let original = catalog.tables.clone();
        assert!(catalog.checkpoint_memory().is_err());
        for (name, table) in original {
            assert!(Arc::ptr_eq(&catalog.tables[&name], &table));
        }
    }

    #[test]
    fn wide_values_nulls_and_group_boundaries() {
        let at = |i| {
            Ok(match i % 5 {
                0 => Null,
                1 => BigInt(i64::MIN),
                2 => BigInt(i64::MAX),
                _ => BigInt(i as i64),
            })
        };
        let s = Segments::build(GROUP + 3, Type::BigInt, false, at).unwrap();
        for i in 0..GROUP + 3 {
            assert_eq!(s.get(i), at(i));
        }
        let constant = Segments::build(120, Type::Int, false, |i| {
            Ok(if i % 2 == 0 { Int(-4) } else { Null })
        })
        .unwrap();
        assert_eq!(constant.get(10).unwrap(), Int(-4));
        assert_eq!(constant.get(11).unwrap(), Null);
    }

    #[test]
    fn computed_tail_and_sparse_recheckpoint() {
        let mut db = Session::default();
        db.execute(
            "create table s as select i from range(3) r(i);
                    create table t(i bigint,v varchar);
                    insert into t values (9,NULL);
                    insert into t select i,concat('x',i) from s;
                    checkpoint",
        )
        .unwrap();
        assert_eq!(
            db.execute_one("select * from t limit 2").unwrap().rows,
            [vec![BigInt(9), Null], vec![BigInt(0), Text("x0".into())]]
        );
        db.execute(
            "delete from t where i=1; checkpoint;
                    update t set i=7 where i=2; checkpoint",
        )
        .unwrap();
        assert_eq!(
            db.execute_one("select i from t order by i").unwrap().rows,
            [0, 7, 9].map(|n| vec![BigInt(n)])
        );
    }

    #[test]
    fn checkpoint_refuses_active_and_retained_updates_not_private_appends() {
        let mut db = Session::default();
        let mut writer = db.connect();
        let mut reader = db.connect();
        db.execute(
            "create table t(k int primary key, v int); insert into t values (1,1); checkpoint",
        )
        .unwrap();
        reader.execute("begin; select * from t").unwrap();
        writer.execute("begin; insert into t values (2,2)").unwrap();
        db.execute_one("checkpoint").unwrap();
        writer
            .execute("update t set k=3 where k=2; commit")
            .unwrap();
        db.execute_one("checkpoint").unwrap();
        assert!(db.execute_one("insert into t values(3,3)").is_err());
        assert!(db.committed.lock().unwrap().tables["t"].batch.is_some());
        writer.execute("begin; update t set k=k where k=1").unwrap();
        assert!(db.execute_one("checkpoint").is_err());
        writer.execute_one("rollback").unwrap();
        db.execute_one("checkpoint").unwrap();
        writer.execute("begin; insert into t values (1,4) on conflict(k) do update set v=excluded.v; commit").unwrap();
        assert!(db.execute_one("checkpoint").is_err());
        assert_eq!(
            reader.execute_one("select * from t").unwrap().rows,
            [vec![Int(1), Int(1)]]
        );
        drop(reader);
        db.execute_one("checkpoint").unwrap();
        assert_eq!(
            db.execute_one("select * from t order by k").unwrap().rows,
            [vec![Int(1), Int(4)], vec![Int(3), Int(2)]]
        );
    }
}

#[test]
fn sealed_source_still_feeds_shared_formatted_inserts() {
    let mut db = crate::Session::default();
    db.execute(
        "create table src as select i from range(20000) r(i);
                create table dst(i bigint,label varchar);
                insert into dst values(-1,'seed'); checkpoint",
    )
    .unwrap();
    let prefix = "x".repeat(16384);
    db.execute_one(&format!(
        "insert into dst select i+10, concat('{prefix}',i+10) from src"
    ))
    .unwrap();
    assert!(matches!(
        &db.committed.lock().unwrap().tables["dst"]
            .batch
            .as_ref()
            .unwrap()
            .body,
        Body::Computed { .. }
    ));
    db.execute_one("checkpoint").unwrap();
    assert_eq!(
        db.execute_one("select * from dst limit 1 offset 20000")
            .unwrap()
            .rows,
        [vec![
            Value::BigInt(20009),
            Value::Text(format!("{prefix}20009"))
        ]]
    );
}

#[test]
fn renamed_committed_rows_still_pin_readers() {
    let mut db = crate::Session::default();
    db.execute("create table t(i int); insert into t values (1); checkpoint")
        .unwrap();
    let mut reader = db.connect();
    reader.execute("begin; select * from t").unwrap();
    db.execute("begin; alter table t rename to s; update s set i=2; commit")
        .unwrap();
    assert!(db.execute_one("checkpoint").is_err());
    assert_eq!(
        reader.execute_one("select * from t").unwrap().rows,
        [vec![Value::Int(1)]]
    );
    reader.execute_one("rollback").unwrap();
    db.execute_one("checkpoint").unwrap();
    assert_eq!(
        db.execute_one("select * from s").unwrap().rows,
        [vec![Value::Int(2)]]
    );
}

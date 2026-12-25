use super::{StoredTable, Table};
use crate::{Catalog, Expr, Output, Row, Session, Type, Value};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::sync::{Arc, Mutex};

// A same-process snapshot, never a DuckDB file. Only decode bytes written
// through our own anonymous descriptor, never input supplied by a test.
struct Snapshot {
    file: File,
    threads: i32,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Schema {
    name: String,
    display_name: String,
    names: Vec<String>,
    types: Vec<Type>,
    defaults: Vec<(Value, Option<String>)>,
    constraints: Vec<super::constraint::Definition>,
    count: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
enum Page {
    Integers,
    Nulls,
    Values,
}

// A tag outside the i32 domain keeps every integer distinct from NULL.
const NULL_WORD: i64 = i64::MIN;
const PAGE_CELLS: usize = 16_384;

fn page_rows(width: usize) -> usize {
    (PAGE_CELLS / width.max(1)).max(1)
}

fn write_rows(writer: &mut impl Write, rows: &[Row], width: usize) -> Result<(), String> {
    let mut words = Vec::new();
    for page in rows.chunks(page_rows(width)) {
        words.clear();
        let mut all_null = true;
        if (1..=PAGE_CELLS).contains(&width) {
            'pack: for row in page {
                for value in row {
                    let n = match value {
                        Value::Int(n) => {
                            all_null = false;
                            i64::from(*n)
                        }
                        Value::Null => NULL_WORD,
                        _ => break 'pack,
                    };
                    words.push(n.to_le_bytes());
                }
            }
        }
        if !words.is_empty() && words.len() == page.len() * width {
            if all_null {
                rmp_serde::encode::write(writer, &Page::Nulls).map_err(storage_error)?;
                continue;
            }
            rmp_serde::encode::write(writer, &Page::Integers).map_err(storage_error)?;
            writer
                .write_all(words.as_flattened())
                .map_err(storage_error)?;
        } else {
            rmp_serde::encode::write(writer, &Page::Values).map_err(storage_error)?;
            rmp_serde::encode::write(writer, page).map_err(storage_error)?;
        }
    }
    Ok(())
}

fn read_rows(reader: &mut impl Read, count: usize, width: usize) -> Result<Vec<Row>, String> {
    let mut rows = Vec::new();
    rows.try_reserve_exact(count).map_err(storage_error)?;
    let mut words = Vec::new();
    while rows.len() < count {
        let n = (count - rows.len()).min(page_rows(width));
        match rmp_serde::from_read(&mut *reader).map_err(storage_error)? {
            Page::Integers => {
                if !(1..=PAGE_CELLS).contains(&width) {
                    return Err("invalid integer page width".into());
                }
                words.resize(n * width, [0; 8]);
                reader
                    .read_exact(words.as_flattened_mut())
                    .map_err(storage_error)?;
                for row in words.chunks_exact(width) {
                    let mut values = Vec::with_capacity(width);
                    for &word in row {
                        values.push(match i64::from_le_bytes(word) {
                            NULL_WORD => Value::Null,
                            n => Value::Int(i32::try_from(n).map_err(storage_error)?),
                        });
                    }
                    rows.push(values);
                }
            }
            Page::Nulls => rows.resize(rows.len() + n, vec![Value::Null; width]),
            Page::Values => {
                let page: Vec<Row> = rmp_serde::from_read(&mut *reader).map_err(storage_error)?;
                if page.len() != n || page.iter().any(|row| row.len() != width) {
                    return Err("invalid temporary database page".into());
                }
                rows.extend(page);
            }
        }
    }
    Ok(rows)
}

fn storage_error(error: impl std::fmt::Display) -> String {
    format!("temporary database: {error}")
}

impl Session {
    /// Discard the current database and create a fresh disposable one.
    pub fn load_temporary(self) -> Result<Self, String> {
        drop(self);
        Ok(Self {
            temporary: Some(tempfile::tempfile().map_err(storage_error)?),
            ..Self::default()
        })
    }

    /// Disconnect, checkpoint committed data and open an independent catalog.
    pub fn restart(self) -> Result<Self, String> {
        self.checkpoint()?.open()
    }

    /// Flush a temporary database on clean shutdown, reporting write errors.
    pub fn close(self) -> Result<(), String> {
        if self.temporary.is_some() {
            self.checkpoint()?;
        }
        Ok(())
    }

    fn checkpoint(self) -> Result<Snapshot, String> {
        let mut file = self.temporary.ok_or("restart requires a temporary load")?;
        drop(self.transaction);
        let catalog = Arc::try_unwrap(self.committed)
            .map_err(|_| "disconnect other sessions before restart")?
            .into_inner()
            .map_err(storage_error)?;
        let threads = catalog.threads.count();
        // No transactions survive a restart. Rebuild row IDs and schema
        // identities from the stored rows instead of persisting MVCC state.
        file.rewind().map_err(storage_error)?;
        file.set_len(0).map_err(storage_error)?;
        let mut writer = BufWriter::new(&mut file);
        rmp_serde::encode::write(&mut writer, &catalog.tables.len()).map_err(storage_error)?;
        for (name, stored) in catalog.tables {
            let stored = Arc::unwrap_or_clone(stored);
            let Output { names, rows } = stored.table.data;
            let schema = Schema {
                name,
                display_name: stored.display_name,
                constraints: stored
                    .constraints
                    .iter()
                    .map(|key| key.definition(&names))
                    .collect(),
                names: stored.column_names,
                types: stored.table.types,
                defaults: stored
                    .defaults
                    .into_iter()
                    .zip(stored.default_sql)
                    .collect(),
                count: rows.len(),
            };
            rmp_serde::encode::write(&mut writer, &schema).map_err(storage_error)?;
            write_rows(&mut writer, &rows, schema.types.len())?;
        }
        writer.flush().map_err(storage_error)?;
        drop(writer);
        Ok(Snapshot { file, threads })
    }
}

impl Snapshot {
    fn open(mut self) -> Result<Session, String> {
        self.file.rewind().map_err(storage_error)?;
        let mut reader = BufReader::new(&self.file);
        let tables: usize = rmp_serde::from_read(&mut reader).map_err(storage_error)?;
        let mut catalog = Catalog::default();
        catalog
            .threads
            .set(Some(Expr::Literal(Value::Int(self.threads))))?;
        for _ in 0..tables {
            let Schema {
                name,
                display_name,
                names,
                types,
                defaults,
                constraints,
                count,
            }: Schema = rmp_serde::from_read(&mut reader).map_err(storage_error)?;
            let rows = read_rows(&mut reader, count, types.len())?;
            let table = Table {
                types,
                data: Output { names, rows },
            };
            let mut stored = StoredTable::new(display_name, table, defaults);
            for constraint in constraints {
                stored.add_constraint(constraint).map_err(storage_error)?;
            }
            catalog.tables.insert(name, Arc::new(stored));
        }
        Ok(Session {
            temporary: Some(self.file),
            variables: Default::default(),
            prepared: Default::default(),
            committed: Arc::new(Mutex::new(catalog)),
            transaction: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_pages_preserve_row_order_and_reject_truncation() {
        let n = page_rows(3);
        let mut rows = vec![vec![Value::Int(i32::MIN), Value::Int(0), Value::Int(i32::MAX)]; n];
        rows.resize(2 * n, vec![Value::Null; 3]);
        rows.push(vec![Value::Int(-1), Value::Null, Value::Int(42)]);
        rows.resize(
            3 * n,
            vec![Value::Null, Value::Int(i32::MIN), Value::Int(i32::MAX)],
        );
        rows.push(vec![Value::Null, Value::Int(1), Value::Bool(true)]);
        let mut bytes = vec![];
        write_rows(&mut bytes, &rows, 3).unwrap();
        assert_eq!(
            read_rows(&mut bytes.as_slice(), rows.len(), 3).unwrap(),
            rows
        );
        for len in [n, bytes.len() - 1] {
            assert!(read_rows(&mut &bytes[..len], rows.len(), 3).is_err());
        }
    }

    #[test]
    fn reopen_rejects_rows_that_violate_checkpointed_keys() {
        let mut db = Session::default().load_temporary().unwrap();
        db.execute("create table t(i int unique); insert into t values (1), (2)")
            .unwrap();
        {
            let mut catalog = db.committed.lock().unwrap();
            let stored = Arc::make_mut(catalog.tables.get_mut("t").unwrap());
            stored.table.data.rows[1][0] = Value::Int(1);
        }
        let error = db.checkpoint().unwrap().open().err().unwrap();
        assert!(error.contains("unique constraint"), "{error}");
    }

    #[test]
    fn checkpoint_drops_catalog_and_requires_file_contents() {
        let mut db = Session::default().load_temporary().unwrap();
        db.execute("create table t(i int); insert into t values (42)")
            .unwrap();
        let old = Arc::downgrade(&db.committed);
        let snapshot = db.checkpoint().unwrap();
        assert!(old.upgrade().is_none());
        assert!(snapshot.file.metadata().unwrap().len() > 0);
        snapshot.file.set_len(0).unwrap();
        assert!(snapshot.open().is_err());
    }

    #[test]
    fn restart_preserves_types_and_settings_not_live_handles() {
        let mut db = Session::default().load_temporary().unwrap();
        db.execute(
            "set threads=1;
                    create table t(i int, f float, d double, b boolean, s varchar);
                    insert into t values (1, 1.25, -4.5, true, 'λ'), (null,null,null,null,null);
                    create table empty_table(x int);
                    set variable n=42;
                    prepare p as select $1",
        )
        .unwrap();
        let expected = db.execute_one("select * from t").unwrap();
        let mut reopened = db.restart().unwrap();
        assert_eq!(
            reopened
                .execute_one("select getvariable('n')")
                .unwrap()
                .rows,
            [vec![Value::Null]]
        );
        assert_eq!(
            reopened
                .execute_one("execute p(1)")
                .unwrap_err()
                .to_string(),
            "unknown prepared statement"
        );
        let actual = reopened.execute_one("select * from t").unwrap();
        assert_eq!(actual.names, expected.names);
        assert_eq!(actual.rows, expected.rows);
        assert_eq!(reopened.committed.lock().unwrap().threads.count(), 1);
        reopened
            .execute("insert into empty_table values (7)")
            .unwrap();
        let _other = reopened.connect();
        assert!(reopened.restart().is_err());
    }
}

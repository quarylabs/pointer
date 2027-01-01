use super::{StoredTable, Table};
use crate::{Catalog, Expr, Output, Row, Session, Type, Value};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, Write};
use std::sync::{Arc, Mutex};

// A same-process snapshot, never a DuckDB file. Only decode bytes written
// through our own anonymous descriptor, never input supplied by a test.
struct Snapshot {
    file: File,
    settings: crate::threads::Snapshot,
    csv: Option<Arc<crate::CsvReader>>,
    parquet: Option<Arc<crate::ParquetReader>>,
    parquet_scans: Arc<std::sync::atomic::AtomicUsize>,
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
    BigInts,
    Nulls,
    Values,
    MixedIntegers(Vec<bool>),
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
        if page.iter().any(|row| row.len() != width) {
            return Err("invalid temporary database row width".into());
        }
        let kind = if (1..=PAGE_CELLS).contains(&width) {
            Page::integer_layout(&page[0])
        } else {
            Page::Values
        };
        if !matches!(kind, Page::Values) {
            'pack: for row in page {
                for (column, value) in row.iter().enumerate() {
                    let wide = kind.is_wide(column);
                    let n = match value {
                        Value::BigInt(n) if wide => {
                            all_null = false;
                            *n
                        }
                        Value::Int(n) if !wide => {
                            all_null = false;
                            i64::from(*n)
                        }
                        Value::Null if !wide => NULL_WORD,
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
            rmp_serde::encode::write(writer, &kind).map_err(storage_error)?;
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

impl Page {
    // Only narrow columns can use the NULL tag. If any later cell disagrees
    // with the first row's layout, write the whole page as Values.
    fn integer_layout(first: &[Value]) -> Self {
        let wide = |v: &Value| matches!(v, Value::BigInt(_));
        if first.iter().all(wide) {
            Self::BigInts
        } else if first.iter().any(wide) {
            Self::MixedIntegers(first.iter().map(wide).collect())
        } else {
            Self::Integers
        }
    }

    fn is_wide(&self, column: usize) -> bool {
        match self {
            Self::MixedIntegers(columns) => columns[column],
            Self::BigInts => true,
            _ => false,
        }
    }
}

fn read_rows(reader: &mut impl Read, count: usize, width: usize) -> Result<Vec<Row>, String> {
    let mut rows = Vec::new();
    rows.try_reserve_exact(count).map_err(storage_error)?;
    let mut words = Vec::new();
    while rows.len() < count {
        let n = (count - rows.len()).min(page_rows(width));
        match rmp_serde::from_read(&mut *reader).map_err(storage_error)? {
            kind @ (Page::Integers | Page::BigInts | Page::MixedIntegers(_)) => {
                if !(1..=PAGE_CELLS).contains(&width)
                    || matches!(&kind, Page::MixedIntegers(columns) if columns.len() != width)
                {
                    return Err("invalid integer page width".into());
                }
                words.resize(n * width, [0; 8]);
                reader
                    .read_exact(words.as_flattened_mut())
                    .map_err(storage_error)?;
                for row in words.chunks_exact(width) {
                    let mut values = Vec::with_capacity(width);
                    for (column, &word) in row.iter().enumerate() {
                        values.push(match i64::from_le_bytes(word) {
                            n if kind.is_wide(column) => Value::BigInt(n),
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

impl Catalog {
    pub(super) fn database_size(&self) -> Result<Table, String> {
        let metadata = self
            .checkpoint
            .as_deref()
            .map(|file| {
                file.lock()
                    .map_err(storage_error)?
                    .metadata()
                    .map_err(storage_error)
            })
            .transpose()?;
        let bytes = metadata.as_ref().map_or(0, std::fs::Metadata::len);
        let (block_size, blocks, free) = match &metadata {
            #[cfg(unix)]
            Some(file) => {
                use std::os::unix::fs::MetadataExt;
                // st_blocks counts allocated 512-byte units, not filesystem I/O sizes.
                let count = i32::try_from(file.blocks()).map_err(storage_error)?;
                (Value::Int(512), Value::Int(count), Value::Int(0))
            }
            _ => (Value::Null, Value::Null, Value::Null),
        };
        let name = if metadata.is_some() {
            "temporary"
        } else {
            "memory"
        };
        Ok(Table {
            types: vec![
                Type::Text,
                Type::Text,
                Type::Int,
                Type::Int,
                Type::Int,
                Type::Int,
                Type::Text,
                Type::Text,
                Type::Text,
            ],
            data: Output {
                names: [
                    "database_name",
                    "database_size",
                    "block_size",
                    "total_blocks",
                    "used_blocks",
                    "free_blocks",
                    "wal_size",
                    "memory_usage",
                    "memory_limit",
                ]
                .map(String::from)
                .into(),
                rows: vec![vec![
                    Value::Text(name.into()),
                    Value::Text(format!("{bytes} bytes")),
                    block_size,
                    blocks.clone(),
                    blocks,
                    free,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ]],
            },
        })
    }

    fn write_snapshot(&self, file: &mut File) -> Result<(), String> {
        let mut writer = BufWriter::new(file);
        rmp_serde::encode::write(&mut writer, &self.tables.len()).map_err(storage_error)?;
        for (name, stored) in &self.tables {
            let Output { names, rows } = &stored.table.data;
            let schema = Schema {
                name: name.clone(),
                display_name: stored.display_name.clone(),
                constraints: stored
                    .constraints
                    .iter()
                    .map(|key| key.definition(names))
                    .collect(),
                names: stored.column_names.clone(),
                types: stored.table.types.clone(),
                defaults: stored
                    .defaults
                    .iter()
                    .cloned()
                    .zip(stored.default_sql.iter().cloned())
                    .collect(),
                count: rows.len(),
            };
            rmp_serde::encode::write(&mut writer, &schema).map_err(storage_error)?;
            write_rows(&mut writer, rows, schema.types.len())?;
            // Preserve compact tails without allocating or serializing repeated prefixes.
            rmp_serde::encode::write(&mut writer, &stored.batch.as_deref())
                .map_err(storage_error)?;
        }
        writer.flush().map_err(storage_error)
    }
}

impl Session {
    pub(crate) fn flush_checkpoint(&mut self) -> Result<(), String> {
        if !self.temporary_owner {
            return Err("checkpoint requires the temporary database owner".into());
        }
        let catalog = self.committed.lock().map_err(storage_error)?;
        // Publish only a fully written snapshot, leaving the old one intact on error.
        let mut file = tempfile::tempfile().map_err(storage_error)?;
        catalog.write_snapshot(&mut file)?;
        // All catalog snapshots share one physical file slot, even during BEGIN.
        let current = catalog
            .checkpoint
            .as_ref()
            .ok_or("missing temporary database")?;
        *current.lock().map_err(storage_error)? = file;
        Ok(())
    }

    /// Discard the current database and create a fresh disposable one.
    pub fn load_temporary(self) -> Result<Self, String> {
        let (csv, parquet, parquet_scans) = {
            let catalog = self.committed.lock().map_err(storage_error)?;
            (
                catalog.csv.clone(),
                catalog.parquet.clone(),
                catalog.parquet_scans.clone(),
            )
        };
        drop(self);
        let file = tempfile::tempfile().map_err(storage_error)?;
        let fresh = Catalog {
            csv,
            parquet,
            parquet_scans,
            checkpoint: Some(Arc::new(Mutex::new(file))),
            ..Catalog::default()
        };
        Ok(Self {
            committed: Arc::new(Mutex::new(fresh)),
            temporary_owner: true,
            ..Self::default()
        })
    }

    /// Disconnect, checkpoint committed data and open an independent catalog.
    pub fn restart(self) -> Result<Self, String> {
        self.checkpoint()?.open()
    }

    /// Flush a temporary database on clean shutdown, reporting write errors.
    pub fn close(self) -> Result<(), String> {
        if self.temporary_owner {
            self.checkpoint()?;
        }
        Ok(())
    }

    fn checkpoint(self) -> Result<Snapshot, String> {
        if !self.temporary_owner {
            return Err("restart requires a temporary load".into());
        }
        drop(self.transaction);
        let mut catalog = Arc::try_unwrap(self.committed)
            .map_err(|_| "disconnect other sessions before restart")?
            .into_inner()
            .map_err(storage_error)?;
        let settings = catalog.threads.snapshot(None);
        let snapshot = catalog
            .checkpoint
            .take()
            .ok_or("missing temporary database")?;
        let mut file = Arc::try_unwrap(snapshot)
            .map_err(|_| "snapshot still in use")?
            .into_inner()
            .map_err(storage_error)?;
        file.rewind().map_err(storage_error)?;
        file.set_len(0).map_err(storage_error)?;
        catalog.write_snapshot(&mut file)?;
        Ok(Snapshot {
            file,
            settings,
            csv: catalog.csv,
            parquet: catalog.parquet,
            parquet_scans: catalog.parquet_scans,
        })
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
            .set(Some(Expr::Literal(Value::Int(self.settings.threads))))?;
        catalog
            .threads
            .set_order(Some(self.settings.preserve_insertion_order));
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
            let batch: Option<super::compact::Batch> =
                rmp_serde::from_read(&mut reader).map_err(storage_error)?;
            if let Some(batch) = batch {
                stored.install_batch(Arc::new(batch));
            }
            for constraint in constraints {
                stored.add_constraint(constraint).map_err(storage_error)?;
            }
            catalog.tables.insert(name, Arc::new(stored));
        }
        catalog.checkpoint = Some(Arc::new(Mutex::new(self.file)));
        catalog.csv = self.csv;
        catalog.parquet = self.parquet;
        catalog.parquet_scans = self.parquet_scans;
        Ok(Session {
            session_order: None,
            temporary_owner: true,
            global_integer_division: Default::default(),
            integer_division: None,
            variables: Default::default(),
            prepared: Default::default(),
            default_null_order: Default::default(),
            random: Default::default(),
            committed: Arc::new(Mutex::new(catalog)),
            transaction: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_file(db: &Session) -> Arc<Mutex<File>> {
        db.committed.lock().unwrap().checkpoint.clone().unwrap()
    }

    fn sizes(db: &mut Session) -> Row {
        let result = db
            .execute_one("SELECT * FROM pragma_database_size()")
            .unwrap();
        assert_eq!(
            result.names,
            [
                "database_name",
                "database_size",
                "block_size",
                "total_blocks",
                "used_blocks",
                "free_blocks",
                "wal_size",
                "memory_usage",
                "memory_limit"
            ]
        );
        assert_eq!(result.rows.len(), 1);
        result.rows.into_iter().next().unwrap()
    }

    #[test]
    fn size_reports_only_backed_metrics_and_requires_no_arguments() {
        let mut db = Session::default();
        let row = sizes(&mut db);
        assert_eq!(row[0], Value::Text("memory".into()));
        assert_eq!(row[1], Value::Text("0 bytes".into()));
        assert!(row[2..].iter().all(|v| *v == Value::Null));
        assert!(
            db.execute_one("SELECT * FROM pragma_database_size('file')")
                .is_err()
        );
        assert!(db.execute_one("CHECKPOINT").is_err());
        let mut db = db.load_temporary().unwrap();
        assert_eq!(sizes(&mut db)[1], Value::Text("0 bytes".into()));
        assert!(db.execute_one("CHECKPOINT other").is_err());
        assert!(db.connect().execute_one("CHECKPOINT").is_err());
    }

    #[test]
    fn size_tracks_committed_snapshots_not_pending_writes() {
        let mut db = Session::default().load_temporary().unwrap();
        db.execute(
            "CREATE TABLE test(a INT, b INT, c INT);
                    INSERT INTO test SELECT i, i, i FROM range(20000) t(i);
                    ALTER TABLE test DROP COLUMN c;
                    CHECKPOINT",
        )
        .unwrap();
        let row = sizes(&mut db);
        let meta = snapshot_file(&db).lock().unwrap().metadata().unwrap();
        assert_eq!(row[0], Value::Text("temporary".into()));
        assert_eq!(row[1], Value::Text(format!("{} bytes", meta.len())));
        assert!(row[6..].iter().all(|v| *v == Value::Null));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let blocks = Value::Int(meta.blocks().try_into().unwrap());
            assert_eq!(
                row[2..6],
                [Value::Int(512), blocks.clone(), blocks, Value::Int(0)]
            );
        }
        assert_eq!(sizes(&mut db.connect()), row);
        db.execute("BEGIN; ALTER TABLE test DROP COLUMN b").unwrap();
        assert!(db.execute_one("CHECKPOINT").is_err());
        db.execute_one("ROLLBACK").unwrap();
        db.execute_one("CHECKPOINT").unwrap();
        assert_eq!(sizes(&mut db)[1], row[1]);
        let blocks = sizes(&mut db)[3].clone();
        db.execute_one(
            "CREATE TABLE total_blocks_tbl AS SELECT total_blocks FROM pragma_database_size()",
        )
        .unwrap();
        let copied = db
            .execute_one(
                "SELECT s.total_blocks, t.total_blocks
            FROM pragma_database_size() AS s, total_blocks_tbl AS t",
            )
            .unwrap();
        assert_eq!(copied.rows, [vec![blocks.clone(), blocks]]);
        db.execute_one("DROP TABLE test").unwrap();
        assert_eq!(sizes(&mut db)[1], row[1]);
        db.execute_one("CHECKPOINT").unwrap();
        let smaller = snapshot_file(&db).lock().unwrap().metadata().unwrap().len();
        assert!(smaller < meta.len());
        let mut db = db.restart().unwrap();
        assert_eq!(sizes(&mut db)[1], Value::Text(format!("{smaller} bytes")));
    }

    #[test]
    fn snapshot_lives_until_the_last_connection_closes() {
        let mut owner = Session::default().load_temporary().unwrap();
        owner.execute("CREATE TABLE t(i INT); CHECKPOINT").unwrap();
        let mut other = owner.connect();
        let file = Arc::downgrade(&snapshot_file(&owner));
        drop(owner);
        let len = file
            .upgrade()
            .unwrap()
            .lock()
            .unwrap()
            .metadata()
            .unwrap()
            .len();
        assert_eq!(sizes(&mut other)[1], Value::Text(format!("{len} bytes")));
        drop(other);
        assert!(file.upgrade().is_none());
    }

    #[test]
    fn transactions_share_checkpoint_allocation_but_not_rows() {
        let mut owner = Session::default().load_temporary().unwrap();
        owner.execute("CREATE TABLE t(i INT); CHECKPOINT").unwrap();
        let mut reader = owner.connect();
        reader.execute_one("BEGIN").unwrap();
        let before = sizes(&mut reader);
        owner
            .execute("INSERT INTO t VALUES (1); CHECKPOINT")
            .unwrap();
        assert_ne!(sizes(&mut reader)[1], before[1]);
        assert_eq!(sizes(&mut reader), sizes(&mut owner));
        assert!(
            reader
                .execute_one("SELECT * FROM t")
                .unwrap()
                .rows
                .is_empty()
        );
    }

    #[test]
    fn explicit_checkpoint_keeps_other_sessions_writes_private() {
        let mut owner = Session::default().load_temporary().unwrap();
        owner.execute("CREATE TABLE t(i INT); CHECKPOINT").unwrap();
        let mut other = owner.connect();
        other.execute("BEGIN; INSERT INTO t VALUES (1)").unwrap();
        let before = sizes(&mut other);
        owner.execute_one("CHECKPOINT").unwrap();
        assert_eq!(sizes(&mut owner)[1], before[1]);
        other.execute_one("COMMIT").unwrap();
        assert_eq!(sizes(&mut owner)[1], before[1]);
        owner.execute_one("CHECKPOINT").unwrap();
        assert_ne!(sizes(&mut other)[1], before[1]);
    }

    #[test]
    fn packed_columns_preserve_bigint_min_and_nullable_integers() {
        let rows = vec![
            vec![Value::Null, Value::BigInt(i64::MIN)],
            vec![Value::Int(i32::MAX), Value::BigInt(i64::MAX)],
        ];
        let mut bytes = vec![];
        write_rows(&mut bytes, &rows, 2).unwrap();
        let kind: Page = rmp_serde::from_read(bytes.as_slice()).unwrap();
        assert!(matches!(kind, Page::MixedIntegers(columns) if columns == [false, true]));
        assert_eq!(read_rows(&mut bytes.as_slice(), 2, 2).unwrap(), rows);
        assert!(read_rows(&mut bytes.as_slice(), 2, 1).is_err());
        assert!(read_rows(&mut &bytes[..bytes.len() - 1], 2, 2).is_err());
    }

    #[test]
    fn incompatible_integer_columns_fall_back_for_the_whole_page() {
        for last in [
            vec![Value::Int(0), Value::Null],
            vec![Value::BigInt(0), Value::BigInt(1)],
            vec![Value::Int(0), Value::Int(1)],
            vec![Value::Bool(true), Value::BigInt(1)],
        ] {
            let rows = vec![vec![Value::Null, Value::BigInt(i64::MIN)], last];
            let mut bytes = vec![];
            write_rows(&mut bytes, &rows, 2).unwrap();
            assert!(matches!(
                rmp_serde::from_read(bytes.as_slice()).unwrap(),
                Page::Values
            ));
            assert_eq!(read_rows(&mut bytes.as_slice(), 2, 2).unwrap(), rows);
        }
    }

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
        rows.resize(
            4 * n,
            vec![
                Value::BigInt(i64::MIN),
                Value::BigInt(0),
                Value::BigInt(i64::MAX),
            ],
        );
        rows.push(vec![Value::BigInt(i64::MIN), Value::Null, Value::Int(1)]);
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
                    set global preserve_insertion_order=false;
                    set session preserve_insertion_order=true;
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
        assert_eq!(
            reopened
                .execute_one(
                    "select current_setting('threads'), current_setting('preserve_insertion_order')"
                )
                .unwrap()
                .rows,
            [[Value::Int(1), Value::Bool(false)]]
        );
        reopened
            .execute("insert into empty_table values (7)")
            .unwrap();
        let _other = reopened.connect();
        assert!(reopened.restart().is_err());
    }
}

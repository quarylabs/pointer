use super::{StoredTable, Table};
use crate::{Catalog, Expr, Session, Value};
use std::fs::File;
use std::io::{BufReader, BufWriter, Seek, Write};
use std::sync::{Arc, Mutex};

// A same-process snapshot, never a DuckDB file. Only decode bytes written
// through our own anonymous descriptor, never input supplied by a test.
struct Snapshot {
    file: File,
    threads: i32,
}

type Tables = Vec<(String, Table, Vec<Value>)>;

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
        let tables: Tables = catalog
            .tables
            .into_iter()
            .map(|(name, stored)| {
                let stored = Arc::unwrap_or_clone(stored);
                (name, stored.table, stored.defaults)
            })
            .collect();
        file.rewind().map_err(storage_error)?;
        file.set_len(0).map_err(storage_error)?;
        let mut writer = BufWriter::new(&mut file);
        rmp_serde::encode::write(&mut writer, &tables).map_err(storage_error)?;
        writer.flush().map_err(storage_error)?;
        drop(writer);
        Ok(Snapshot { file, threads })
    }
}

impl Snapshot {
    fn open(mut self) -> Result<Session, String> {
        self.file.rewind().map_err(storage_error)?;
        let tables: Tables =
            rmp_serde::from_read(BufReader::new(&self.file)).map_err(storage_error)?;
        let mut catalog = Catalog::default();
        catalog
            .threads
            .set(Some(Expr::Literal(Value::Int(self.threads))))?;
        for (name, table, defaults) in tables {
            catalog
                .tables
                .insert(name, Arc::new(StoredTable::new(table, defaults)));
        }
        Ok(Session {
            temporary: Some(self.file),
            committed: Arc::new(Mutex::new(catalog)),
            transaction: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    create table empty_table(x int)",
        )
        .unwrap();
        let expected = db.execute_one("select * from t").unwrap();
        let mut reopened = db.restart().unwrap();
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

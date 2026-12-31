use super::variables::{Action, Lookups};
use super::{Catalog, Output, Parser, Result, Session};
use super::{attachment::SharedCatalog, query::Statement};
use std::sync::Arc;

pub(super) enum Command {
    Catalog(super::attachment::Action),
    BindDivision(Vec<super::Token>),
    BindError(&'static str),
    Prepared(super::prepared::Action),
    Begin,
    Checkpoint,
    Commit,
    Rollback,
    Sql(
        Box<Action>,
        Option<Arc<std::sync::OnceLock<i32>>>,
        Option<Arc<std::sync::OnceLock<super::query::NullOrder>>>,
        Lookups,
        Vec<String>,
    ),
}

impl Parser {
    pub(super) fn command(&mut self) -> Result<Command> {
        if let Some(action) = self.catalog_action()? {
            return Ok(Command::Catalog(action));
        }
        if self.keyword("checkpoint") {
            return Ok(Command::Checkpoint);
        }
        if let Some(action) = self.prepared_action()? {
            return Ok(Command::Prepared(action));
        }
        let command = if self.keyword("begin") {
            Command::Begin
        } else if self.keyword("commit") {
            Command::Commit
        } else if self.keyword("rollback") {
            Command::Rollback
        } else {
            // Validate the batch up front, but fold constant branches only with
            // the division mode in effect when this statement runs.
            let tokens = self.tokens.as_slice();
            let len = tokens
                .iter()
                .take_while(|t| **t != super::Token::SemiColon)
                .count();
            let deferred = tokens[..len]
                .contains(&super::Token::Div)
                .then(|| tokens[..len].to_vec());
            let command = self.sql_command()?;
            return Ok(deferred.map_or(command, Command::BindDivision));
        };
        self.keyword("transaction");
        Ok(command)
    }

    pub(super) fn sql_command(&mut self) -> Result<Command> {
        Ok(Command::Sql(
            Box::new(self.action()?),
            self.current_threads.take(),
            self.current_null_order.take(),
            std::mem::take(&mut self.lookups),
            std::mem::take(&mut self.nested_table_roots),
        ))
    }
}

pub(super) struct Transaction {
    active: Snapshot,
    writer: Option<Writer>,
    pending: Option<super::query::PendingAppend>,
    aborted: bool,
    schema_claims: Vec<SchemaClaim>,
}

// Claims live on the transaction, not its snapshot, so publication holds them
// through commit and rollback or disconnect releases them automatically.
pub(super) struct SchemaClaim {
    target: SharedCatalog,
    path: Vec<String>,
}

impl SchemaClaim {
    pub(super) fn check(
        catalog: &Catalog,
        path: &[String],
        transaction: Option<(&SharedCatalog, &mut Vec<Self>)>,
    ) -> Result<()> {
        let conflict = || {
            let parent = path[..path.len() - 1].join(r"\0");
            let child = path.join(r"\0");
            format!(
                r#"TransactionContext Error: Catalog write-write conflict on create with "Schema\0{parent}\0\0Schema\0{child}""#
            )
        };
        if let Some((target, claims)) = transaction {
            let mut live = target.lock().unwrap();
            if live.schemas.contains(path) || !live.pending_schemas.insert(path.to_vec()) {
                return Err(conflict());
            }
            claims.push(Self {
                target: target.clone(),
                path: path.to_vec(),
            });
        } else if catalog.pending_schemas.contains(path) {
            return Err(conflict());
        }
        Ok(())
    }
}

impl Drop for SchemaClaim {
    fn drop(&mut self) {
        self.target
            .lock()
            .unwrap()
            .pending_schemas
            .remove(&self.path);
    }
}

enum Writer {
    Active,
    Other(SharedCatalog, Box<Snapshot>),
}

struct Snapshot {
    base: Catalog,
    working: Catalog,
}

impl Snapshot {
    fn new(target: &SharedCatalog) -> Self {
        let base = target.lock().unwrap().clone();
        Self {
            working: base.clone(),
            base,
        }
    }

    fn publish(self, committed: &mut Catalog) -> Result<()> {
        // Stage all changes before publishing any, including both sides of a rename.
        let mut next = committed.clone();
        for schema in self.working.schemas.difference(&self.base.schemas) {
            if !next.schemas.insert(schema.clone()) {
                return Err("transaction conflict: schema created".into());
            }
        }
        for (name, base) in &self.base.tables {
            let local = self.working.tables.get(name);
            if local.is_some_and(|t| t.unchanged_from(base)) {
                continue;
            }
            let current = next
                .tables
                .get_mut(name)
                .ok_or("transaction conflict: table dropped")?;
            if current.unchanged_from(base) {
                if let Some(table) = local {
                    *current = table.clone();
                } else {
                    next.tables.remove(name);
                }
            } else if let Some(table) = local {
                Arc::make_mut(current).merge(base, table)?;
            } else {
                return Err("transaction conflict: table changed".into());
            }
        }
        for (name, table) in self.working.tables {
            if !self.base.tables.contains_key(&name) && next.tables.insert(name, table).is_some() {
                return Err("transaction conflict: table created".into());
            }
        }
        *committed = next;
        Ok(())
    }
}

impl Session {
    /// Open an independent connection to the same in-memory database.
    pub fn connect(&self) -> Self {
        Self {
            committed: self.committed.clone(),
            attachments: self.attachments.clone(),
            selected: None,
            global_integer_division: self.global_integer_division.clone(),
            integer_division: None,
            temporary_owner: false,
            transaction: None,
            variables: Default::default(),
            prepared: Default::default(),
            default_null_order: Default::default(),
            random: Default::default(),
        }
    }

    pub(super) fn commands(&mut self, sql: &str) -> Result<Vec<Command>> {
        self.parse(sql).inspect_err(|_| self.abort())
    }

    fn abort(&mut self) {
        if let Some(tx) = &mut self.transaction {
            tx.aborted = true;
        }
    }

    pub(super) fn run(&mut self, command: Command) -> Result<Output> {
        match command {
            Command::Catalog(action) => {
                if self.transaction.is_some() {
                    self.abort();
                    return Err("cannot attach or switch catalogs inside a transaction".into());
                }
                self.change_catalog(action)?;
            }
            Command::BindDivision(tokens) => {
                let mode = self.division_mode();
                let mut parser = Parser {
                    random: self.random.clone(),
                    tokens: tokens.into_iter(),
                    prepared_division: Some(matches!(
                        mode,
                        super::variables::DivisionMode::Integer
                    )),
                    ..Default::default()
                };
                let command = parser.sql_command().inspect_err(|_| self.abort())?;
                if let Command::Sql(_, _, _, lookups, _) = &command {
                    // A concurrent SET GLOBAL cannot split / and current_setting.
                    lookups.bind_division(|| mode);
                }
                return self.run(parser.bind_error.map_or(command, Command::BindError));
            }
            Command::Checkpoint => {
                if self.transaction.is_some() {
                    self.abort();
                    return Err("cannot checkpoint inside a transaction".into());
                }
                self.flush_checkpoint()?;
            }
            Command::BindError(message) => {
                self.abort();
                return Err(message.into());
            }
            Command::Prepared(action) => {
                if self.transaction.as_ref().is_some_and(|tx| tx.aborted) {
                    return Err("transaction is aborted".into());
                }
                return self.run_prepared(action).inspect_err(|_| self.abort());
            }
            Command::Begin => {
                if self.transaction.is_some() {
                    self.abort();
                    return Err("transaction already active".into());
                }
                self.transaction = Some(Transaction {
                    active: Snapshot::new(self.active_catalog()),
                    writer: None,
                    pending: None,
                    aborted: false,
                    schema_claims: Vec::new(),
                });
            }
            Command::Commit | Command::Rollback => {
                let mut tx = self.transaction.take().ok_or("no active transaction")?;
                if matches!(command, Command::Commit) && !tx.aborted {
                    if let Some(batch) = tx.pending.take() {
                        batch.flush(&mut tx.active.working)?;
                    }
                    match tx.writer {
                        Some(Writer::Other(target, snapshot)) => {
                            snapshot.publish(&mut target.lock().unwrap())?
                        }
                        Some(Writer::Active) => tx
                            .active
                            .publish(&mut self.active_catalog().lock().unwrap())?,
                        None => {}
                    }
                }
            }
            Command::Sql(action, current_threads, current_null_order, lookups, roots) => {
                if self.transaction.as_ref().is_some_and(|tx| tx.aborted) {
                    return Err("transaction is aborted".into());
                }
                // A catalog shadows a nested schema even when the target is missing.
                // Never redirect unsupported catalog-qualified writes to a local table.
                for root in roots {
                    if matches!(root.as_str(), "temp" | "system")
                        || self.lookup_catalog(&root).is_some()
                    {
                        self.abort();
                        return Err(format!(
                            "catalog-qualified table names are unsupported: {root}"
                        ));
                    }
                }
                // Batches parse up front, but settings are stable only within a statement.
                if let Some(value) = current_null_order {
                    value.get_or_init(|| self.default_null_order);
                }
                if let Some(value) = current_threads {
                    value.get_or_init(|| self.active_catalog().lock().unwrap().threads.count());
                }
                return self
                    .execute_action(*action, lookups)
                    .inspect_err(|_| self.abort());
            }
        }
        Ok(Output::default())
    }

    fn schema_target(&self, parents: &mut Vec<String>, name: &str) -> Result<SharedCatalog> {
        let system = || "Binder Error: Cannot create schema in system catalog".to_string();
        if let Some(root) = parents.first() {
            if root.eq_ignore_ascii_case("system") {
                return Err(system());
            }
            if root.eq_ignore_ascii_case("temp") {
                Catalog::default().schema_parent(&parents[1..])?;
                return Err(format!(
                    r#"Invalid Input Error: Cannot create non-temporary entry "{name}" in temporary catalog"#
                ));
            }
            // A matching catalog wins even when its parent path is missing.
            if let Some(target) = self.lookup_catalog(root) {
                parents.remove(0);
                return Ok(target);
            }
        }
        let root = parents.first().map_or(name, String::as_str);
        if root.eq_ignore_ascii_case("pg_catalog")
            || root.eq_ignore_ascii_case("information_schema")
        {
            return Err(system());
        }
        Ok(self.active_catalog().clone())
    }

    pub(super) fn run_statement(&mut self, mut stmt: Statement) -> Result<Output> {
        let read = matches!(stmt, Statement::Read(_));
        if !read && !matches!(stmt, Statement::Threads(_)) {
            let active = self.active_catalog();
            let target = match &mut stmt {
                Statement::CreateSchema(parents, name, _) => self.schema_target(parents, name)?,
                _ => active.clone(),
            };
            let local = Arc::ptr_eq(active, &target);
            if let Some(tx) = &mut self.transaction {
                // Reads stay on the selected snapshot even when another catalog owns the writes.
                let writer = tx.writer.get_or_insert_with(|| {
                    if local {
                        Writer::Active
                    } else {
                        Writer::Other(target.clone(), Box::new(Snapshot::new(&target)))
                    }
                });
                match writer {
                    Writer::Active if local => {
                        return tx.active.working.run(
                            stmt,
                            Some(&mut tx.pending),
                            Some((&target, &mut tx.schema_claims)),
                        );
                    }
                    Writer::Other(db, snapshot) if Arc::ptr_eq(db, &target) => {
                        return snapshot.working.run(
                            stmt,
                            None,
                            Some((&target, &mut tx.schema_claims)),
                        );
                    }
                    _ => {
                        return Err(
                            "a single transaction can only write to a single attached database"
                                .into(),
                        );
                    }
                }
            } else if !local {
                return target.lock().unwrap().run(stmt, None, None);
            }
        }
        self.with_catalog(read, |catalog, pending| catalog.run(stmt, pending, None))
    }

    pub(super) fn with_catalog<T>(
        &mut self,
        read_only: bool,
        run: impl FnOnce(&mut Catalog, Option<&mut Option<super::query::PendingAppend>>) -> Result<T>,
    ) -> Result<T> {
        let Some(tx) = &mut self.transaction else {
            if read_only && Arc::strong_count(self.active_catalog()) > 1 {
                // Keep a consistent view without locking out other connections during evaluation.
                let mut snapshot = self.active_catalog().lock().unwrap().clone();
                return run(&mut snapshot, None);
            }
            return run(&mut self.active_catalog().lock().unwrap(), None);
        };
        if read_only && let Some(batch) = tx.pending.take() {
            batch.flush(&mut tx.active.working)?;
        }
        run(&mut tx.active.working, Some(&mut tx.pending))
    }
}

#[cfg(test)]
mod append_tests {
    use super::*;
    use crate::Value::Int;

    fn start() -> Session {
        let mut db = Session::default();
        db.execute("create table t(a int, b int); insert into t values (1,2); begin; insert into t values (3,4)").unwrap();
        db
    }

    #[test]
    fn rollback_keeps_the_snapshot_shared_through_private_edits() {
        for sql in [
            "delete from t where a=3",
            "update t set a=b,b=a",
            "alter table t drop column b",
        ] {
            let mut db = start();
            db.execute_one(sql).unwrap();
            let tx = db.transaction.as_ref().unwrap();
            let key = tx.active.base.tables.keys().next().unwrap();
            assert!(Arc::ptr_eq(
                &tx.active.base.tables[key],
                &tx.active.working.tables[key]
            ));
            db.execute_one("rollback").unwrap();
            assert_eq!(
                db.execute_one("select * from t").unwrap().rows,
                [vec![Int(1), Int(2)]]
            );
        }
    }

    #[test]
    fn edits_see_both_slices_and_flush_before_dependent_statements() {
        let mut db = start();
        let mut other = db.connect();
        db.execute_one("update t set a=b,b=a").unwrap();
        assert_eq!(
            other.execute_one("select * from t").unwrap().rows,
            [vec![Int(1), Int(2)]]
        );
        assert_eq!(
            db.execute_one("select * from t").unwrap().rows,
            [vec![Int(2), Int(1)], vec![Int(4), Int(3)]]
        );
        db.execute("delete from t where a=2; commit; begin; insert into t values (5,6); alter table t drop column b; commit").unwrap();
        assert_eq!(
            other.execute_one("select * from t").unwrap().rows,
            [vec![Int(4)], vec![Int(5)]]
        );
    }

    #[test]
    fn buffered_appends_preserve_update_sources_and_catalog_metadata() {
        let mut db = start();
        db.execute_one("update t dst set b=src.b from t src where dst.a=1 and src.a=3")
            .unwrap();
        assert_eq!(
            db.execute_one("select b from t").unwrap().rows,
            [vec![Int(4)], vec![Int(4)]]
        );
        db.execute("rollback; begin; insert into t values (3,4); alter table t drop column a")
            .unwrap();
        let columns = db.execute_one("describe t").unwrap();
        assert_eq!(columns.rows.len(), 1);
        assert_eq!(columns.rows[0][0], crate::Value::Text("b".into()));
    }

    #[test]
    fn returning_projects_pending_rows_and_flushes_before_edits() {
        let mut db = start();
        assert_eq!(
            db.execute_one("update t set b=5 where a=3 returning b")
                .unwrap()
                .rows,
            [vec![Int(5)]]
        );
        db.execute("rollback; begin").unwrap();
        assert_eq!(
            db.execute_one("insert into t values (6,7) returning a")
                .unwrap()
                .rows,
            [vec![Int(6)]]
        );
        assert_eq!(
            db.execute_one("delete from t where a=6 returning b")
                .unwrap()
                .rows,
            [vec![Int(7)]]
        );
    }

    #[test]
    fn buffered_edits_report_affected_rows() {
        for (sql, count) in [
            ("update t set a=a", 2),
            ("delete from t where a=3", 1),
            ("delete from t where a=9", 0),
        ] {
            let result = start().execute_one(sql).unwrap();
            assert_eq!(result.names, ["Count"]);
            assert_eq!(result.rows, [vec![crate::Value::BigInt(count)]]);
        }
    }

    #[test]
    fn staged_edits_validate_now_and_preserve_conflict_detection() {
        for sql in [
            "update t set a='bad' where a=3",
            "delete from t where missing=1",
            "alter table t drop column missing",
        ] {
            let mut db = start();
            assert!(db.execute_one(sql).is_err());
            db.execute_one("commit").unwrap();
            assert_eq!(
                db.execute_one("select * from t").unwrap().rows,
                [vec![Int(1), Int(2)]]
            );
        }
        let mut db = start();
        let mut other = db.connect();
        db.execute_one("update t set a=a").unwrap();
        other.execute_one("update t set a=9").unwrap();
        assert!(db.execute_one("commit").is_err());
        assert_eq!(
            other.execute_one("select * from t").unwrap().rows,
            [vec![Int(9), Int(2)]]
        );
    }

    #[test]
    fn private_deletes_merge_without_replaying_on_concurrent_inserts() {
        let mut db = start();
        let mut other = db.connect();
        db.execute_one("delete from t where a=1").unwrap();
        other.execute_one("insert into t values (1,5)").unwrap();
        db.execute_one("commit").unwrap();
        assert_eq!(
            other.execute_one("select * from t").unwrap().rows,
            [vec![Int(1), Int(5)], vec![Int(3), Int(4)]]
        );
    }
}

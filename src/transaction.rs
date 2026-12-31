use super::attachment::{Prefix, Scope};
use super::variables::{Action, Lookups};
use super::{Catalog, Output, Parser, Result, Session};
use super::{attachment::SharedCatalog, query::Statement};
use std::{collections::HashMap, sync::Arc};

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
        Vec<Prefix>,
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
            std::mem::take(&mut self.prefixes),
        ))
    }
}

pub(super) struct Transaction {
    active: Snapshot,
    others: HashMap<String, (SharedCatalog, Snapshot)>,
    writer: Option<String>,
    pending: Option<super::query::PendingAppend>,
    aborted: bool,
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
                    others: HashMap::new(),
                    writer: None,
                    pending: None,
                    aborted: false,
                });
            }
            Command::Commit | Command::Rollback => {
                let mut tx = self.transaction.take().ok_or("no active transaction")?;
                if matches!(command, Command::Commit) && !tx.aborted {
                    if let Some(batch) = tx.pending.take() {
                        batch.flush(&mut tx.active.working)?;
                    }
                    if let Some(writer) = tx.writer {
                        let (target, snapshot) = tx
                            .others
                            .remove(&writer)
                            .unwrap_or_else(|| (self.active_catalog().clone(), tx.active));
                        snapshot.publish(&mut target.lock().unwrap())?;
                    }
                }
            }
            Command::Sql(action, current_threads, current_null_order, lookups, prefixes) => {
                if self.transaction.as_ref().is_some_and(|tx| tx.aborted) {
                    return Err("transaction is aborted".into());
                }
                // Batches parse up front, but settings are stable only within a statement.
                if let Some(value) = current_null_order {
                    value.get_or_init(|| self.default_null_order);
                }
                if let Some(value) = current_threads {
                    value.get_or_init(|| self.active_catalog().lock().unwrap().threads.count());
                }
                return self
                    .execute_action(*action, lookups, prefixes)
                    .inspect_err(|_| self.abort());
            }
        }
        Ok(Output::default())
    }

    pub(super) fn check_switch(&self, catalog: &SharedCatalog) -> Result<()> {
        if self.transaction.is_some() && !Arc::ptr_eq(self.active_catalog(), catalog) {
            return Err("cannot switch catalogs inside a transaction".into());
        }
        Ok(())
    }

    pub(super) fn schema_exists(&self, catalog: &SharedCatalog, key: &str) -> bool {
        if let Some(tx) = &self.transaction {
            if Arc::ptr_eq(self.active_catalog(), catalog) {
                return tx.active.working.has_schema(key);
            }
            if let Some((_, snapshot)) = tx.others.values().find(|(db, _)| Arc::ptr_eq(db, catalog))
            {
                return snapshot.working.has_schema(key);
            }
        }
        catalog.lock().unwrap().has_schema(key)
    }

    pub(super) fn run_statement(
        &mut self,
        mut stmt: Statement,
        prefixes: Vec<Prefix>,
    ) -> Result<Output> {
        let read = matches!(stmt, Statement::Read(_));
        let schema_db = match &stmt {
            Statement::CreateSchema(Some(db), name, _) => {
                if db.eq_ignore_ascii_case("system") {
                    return Err("Binder Error: Cannot create schema in system catalog".into());
                }
                if db.eq_ignore_ascii_case("temp") {
                    return Err(format!(
                        r#"Invalid Input Error: Cannot create non-temporary entry "{name}" in temporary catalog"#
                    ));
                }
                Some(db.clone())
            }
            _ => None,
        };
        let write = !read && !matches!(stmt, Statement::Threads(_));
        let create = matches!(stmt, Statement::Create(..) | Statement::CreateAs(..));
        let scope = self.resolve_catalogs(prefixes, stmt.target(), schema_db, write, create)?;
        self.with_catalog(read, scope, |catalog, pending| catalog.run(stmt, pending))
    }

    pub(super) fn resolve_catalogs(
        &mut self,
        prefixes: Vec<Prefix>,
        target: Option<&mut super::query::TableName>,
        schema_db: Option<String>,
        write: bool,
        create: bool,
    ) -> Result<Option<(SharedCatalog, Scope)>> {
        if self.selected.is_none()
            && prefixes.is_empty()
            && schema_db.is_none()
            && (!write || self.transaction.is_none())
        {
            return Ok(None);
        }
        let selected = self.current_database().to_ascii_lowercase();
        let mut catalogs = HashMap::from([(selected.clone(), self.active_catalog().clone())]);
        let mut path = Vec::new();
        if let Some(selection) = &self.selected {
            for entry in &selection.entries {
                let db = entry
                    .database
                    .as_deref()
                    .unwrap_or(&selected)
                    .to_ascii_lowercase();
                catalogs
                    .entry(db.clone())
                    .or_insert_with(|| self.lookup_catalog(&db).unwrap());
                path.push((db, entry.schema.to_ascii_lowercase()));
            }
        }
        path.push((selected.clone(), "main".into()));
        for prefix in prefixes
            .into_iter()
            .chain(schema_db.clone().map(Prefix::Catalog))
        {
            let required = matches!(prefix, Prefix::Catalog(_));
            let (Prefix::Either(db) | Prefix::Catalog(db)) = prefix;
            let Some(catalog) = self.lookup_catalog(&db) else {
                if required {
                    return Err(format!(
                        r#"Catalog Error: "{db}" is not a catalog or schema"#
                    ));
                }
                continue;
            };
            if !required
                && self.transaction.as_ref().map_or_else(
                    || self.active_catalog().lock().unwrap().has_schema(&db),
                    |tx| tx.active.working.has_schema(&db),
                )
            {
                return Err(format!(
                    r#"Binder Error: Ambiguous reference to catalog or schema "{db}""#
                ));
            }
            catalogs.insert(db.to_ascii_lowercase(), catalog);
        }
        if let Some(tx) = &mut self.transaction {
            for (db, catalog) in &catalogs {
                if db != &selected {
                    tx.others
                        .entry(db.clone())
                        .or_insert_with(|| (catalog.clone(), Snapshot::new(catalog)));
                }
            }
        }
        let mut dest = schema_db.map_or_else(|| selected.clone(), |db| db.to_ascii_lowercase());
        if let Some(name) = target {
            let (db, key) = name.resolve(|prefix| catalogs.contains_key(prefix), &path);
            if let Some(db) = db {
                dest = db.to_owned();
                *name = key.into_owned();
            } else if name.unqualified() && !create && path.iter().any(|(db, _)| db != &selected) {
                // A write may target a later catalog. Route it before choosing
                // the transaction writer, using the same order as reads.
                dest = name
                    .clone()
                    .bind_path(&path, |db, key| match &self.transaction {
                        Some(tx) if db == selected => tx.active.working.tables.contains_key(key),
                        Some(tx) => tx.others[db].1.working.tables.contains_key(key),
                        None => catalogs[db].lock().unwrap().tables.contains_key(key),
                    })
                    .to_owned();
            }
        }
        if let Some(tx) = &mut self.transaction
            && write
            && tx.writer.get_or_insert_with(|| dest.clone()) != &dest
        {
            return Err("a single transaction can only write to a single attached database".into());
        }
        let target = catalogs.remove(&dest).unwrap();
        let mut others = HashMap::new();
        // Never hold a catalog lock while acquiring another.
        for (db, catalog) in catalogs {
            let snapshot = match &self.transaction {
                Some(tx) if db == selected => tx.active.working.clone(),
                Some(tx) => tx.others[&db].1.working.clone(),
                None => catalog.lock().unwrap().clone(),
            };
            others.insert(db, snapshot);
        }
        Ok(Some((
            target,
            Scope {
                target: dest,
                selected,
                path,
                others,
            },
        )))
    }

    pub(super) fn with_catalog<T>(
        &mut self,
        read_only: bool,
        scope: Option<(SharedCatalog, Scope)>,
        run: impl FnOnce(&mut Catalog, Option<&mut Option<super::query::PendingAppend>>) -> Result<T>,
    ) -> Result<T> {
        let (target, scope) = match scope {
            Some((target, scope)) => (target, Some(Box::new(scope))),
            None => (self.active_catalog().clone(), None),
        };
        let other = scope
            .as_ref()
            .filter(|s| s.target != s.selected)
            .map(|s| s.target.clone());
        let evaluate = |catalog: &mut Catalog, pending| {
            catalog.scope = scope;
            let result = run(catalog, pending);
            catalog.scope = None;
            result
        };
        let Some(tx) = &mut self.transaction else {
            if read_only && Arc::strong_count(&target) > 2 {
                let mut snapshot = target.lock().unwrap().clone();
                return evaluate(&mut snapshot, None);
            }
            return evaluate(&mut target.lock().unwrap(), None);
        };
        if let Some(db) = other {
            return evaluate(&mut tx.others.get_mut(&db).unwrap().1.working, None);
        }
        if read_only && let Some(batch) = tx.pending.take() {
            batch.flush(&mut tx.active.working)?;
        }
        evaluate(&mut tx.active.working, Some(&mut tx.pending))
    }
}

#[cfg(test)]
#[test]
fn mixed_path_write_rebinds_against_the_statement_snapshot() {
    let mut db = Session::default();
    db.execute(
        "attach ':memory:' as d; create schema d.first_s;
        create table d.main.t as select 1 i;
        set search_path='main,d.first_s,d.main'",
    )
    .unwrap();
    let Command::Sql(action, _, _, _, prefixes) = db
        .commands("insert into t select * from t")
        .unwrap()
        .pop()
        .unwrap()
    else {
        panic!()
    };
    let Action::Statement(mut stmt) = *action else {
        panic!()
    };
    let scope = db
        .resolve_catalogs(prefixes, stmt.target(), None, true, false)
        .unwrap();
    db.connect()
        .execute_one("create table d.first_s.t as select 2 i")
        .unwrap();
    db.with_catalog(false, scope, |catalog, pending| catalog.run(stmt, pending))
        .unwrap();
    assert_eq!(
        db.execute_one("from d.main.t").unwrap().rows,
        [[crate::Value::Int(1)]]
    );
    assert_eq!(
        db.execute_one("from d.first_s.t").unwrap().rows,
        vec![vec![crate::Value::Int(2)]; 2]
    );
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

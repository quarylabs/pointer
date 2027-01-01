use super::variables::{Action, Lookups};
use super::{Catalog, Output, Parser, Result, Session};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

pub(super) enum Command {
    BindDivision(Vec<super::Token>),
    BindError(&'static str),
    Prepared(super::prepared::Action),
    Begin,
    Join(String),
    Checkpoint,
    Commit,
    Rollback,
    Sql(
        Box<Action>,
        Option<super::Settings>,
        Option<Arc<std::sync::OnceLock<super::query::NullOrder>>>,
        Lookups,
    ),
}

impl Parser {
    pub(super) fn command(&mut self) -> Result<Command> {
        if self.keyword("join") {
            let invalid = "Parser Error: expected JOIN TRANSACTION 'identifier'";
            if !self.keyword("transaction") {
                return Err(invalid.into());
            }
            let id = match self.tokens.next() {
                Some(super::Token::SingleQuotedString(id)) => id,
                Some(super::Token::DollarQuotedString(id)) => id.value,
                _ => return Err(invalid.into()),
            };
            if !matches!(self.peek(), super::Token::SemiColon | super::Token::EOF) {
                return Err(invalid.into());
            }
            return Ok(Command::Join(id));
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
            self.settings.take(),
            self.current_null_order.take(),
            std::mem::take(&mut self.lookups),
        ))
    }
}

pub(super) type Registry = Arc<Mutex<HashMap<String, Weak<Mutex<Transaction>>>>>;

struct Registration {
    id: String,
    registry: Registry,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.registry.lock().unwrap().remove(&self.id);
    }
}

// Each live connection owns exactly one strong reference. The registry never
// keeps a transaction alive; upgrading a weak reference races atomically with
// the last participant leaving.
pub(super) struct Participant(Option<Arc<Mutex<Transaction>>>);

impl Participant {
    fn new(tx: Arc<Mutex<Transaction>>) -> Self {
        Self(Some(tx))
    }

    fn begin(base: Catalog) -> Self {
        Self::new(Arc::new(Mutex::new(Transaction {
            registration: None,
            rolled_back: false,
            working: base.clone(),
            base,
            pending: None,
            aborted: false,
        })))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Transaction> {
        self.0.as_ref().unwrap().lock().unwrap()
    }

    fn share(&self) -> Result<String> {
        let mut tx = self.lock();
        if let Some(entry) = &tx.registration {
            return Ok(entry.id.clone());
        }
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
        bytes[6] = (bytes[6] & 15) | 64;
        bytes[8] = (bytes[8] & 63) | 128;
        let hex = format!("{:032x}", u128::from_be_bytes(bytes));
        let id = format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        let registry = tx.base.shared_transactions.clone();
        registry
            .lock()
            .unwrap()
            .insert(id.clone(), Arc::downgrade(self.0.as_ref().unwrap()));
        tx.registration = Some(Registration {
            id: id.clone(),
            registry,
        });
        Ok(id)
    }

    fn commit(mut self, committed: &Mutex<Catalog>) -> Result<()> {
        // Only the final voter publishes. Unlike try_unwrap, concurrent
        // into_inner calls guarantee exactly one winner.
        if let Some(tx) = Arc::into_inner(self.0.take().unwrap()) {
            let mut tx = tx.into_inner().unwrap();
            if tx.aborted {
                return Ok(());
            }
            if tx.rolled_back {
                return Err(
                    "Failed to commit: a connection sharing the transaction rolled it back".into(),
                );
            }
            if let Some(batch) = tx.pending.take() {
                batch.flush(&mut tx.working)?;
            }
            tx.publish(&mut committed.lock().unwrap())?;
        }
        Ok(())
    }
}

impl Drop for Participant {
    fn drop(&mut self) {
        // Both explicit rollback and disconnect vote against publication.
        if let Some(tx) = self.0.take() {
            tx.lock().unwrap().rolled_back = true;
        }
    }
}

pub(super) struct Transaction {
    registration: Option<Registration>,
    rolled_back: bool,
    base: Catalog,
    working: Catalog,
    pending: Option<super::query::PendingAppend>,
    aborted: bool,
}

impl Transaction {
    fn publish(self, committed: &mut Catalog) -> Result<()> {
        // Stage all changes before publishing any, including both sides of a rename.
        let mut next = committed.clone();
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
    pub(super) fn init_settings(&self, settings: &super::Settings) {
        settings.get_or_init(|| {
            self.committed
                .lock()
                .unwrap()
                .threads
                .snapshot(self.session_order)
        });
    }

    /// Open an independent connection to the same in-memory database.
    pub fn connect(&self) -> Self {
        Self {
            committed: self.committed.clone(),
            global_integer_division: self.global_integer_division.clone(),
            integer_division: None,
            temporary_owner: false,
            transaction: None,
            session_order: None,
            variables: Default::default(),
            prepared: Default::default(),
            default_null_order: Default::default(),
            random: Default::default(),
        }
    }

    pub(super) fn commands(&mut self, sql: &str) -> Result<Vec<Command>> {
        self.parse(sql).inspect_err(|_| self.abort())
    }

    pub(super) fn share_transaction(&self) -> Result<String> {
        self.transaction
            .as_ref()
            .ok_or("a transaction can only be shared from within a BEGIN TRANSACTION block")?
            .share()
    }

    fn abort(&mut self) {
        if let Some(tx) = &mut self.transaction {
            tx.lock().aborted = true;
        }
    }

    pub(super) fn run(&mut self, command: Command) -> Result<Output> {
        match command {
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
                if let Command::Sql(_, _, _, lookups) = &command {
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
                if self
                    .transaction
                    .as_ref()
                    .is_some_and(|tx| tx.lock().aborted)
                {
                    return Err("transaction is aborted".into());
                }
                return self.run_prepared(action).inspect_err(|_| self.abort());
            }
            Command::Begin => {
                if self.transaction.is_some() {
                    self.abort();
                    return Err("transaction already active".into());
                }
                let base = self.committed.lock().unwrap().clone();
                self.transaction = Some(Participant::begin(base));
            }
            Command::Join(id) => {
                if self.transaction.is_some() {
                    return Err("cannot join a transaction within a transaction".into());
                }
                let registry = self.committed.lock().unwrap().shared_transactions.clone();
                let tx = registry
                    .lock()
                    .unwrap()
                    .get(&id)
                    .and_then(Weak::upgrade)
                    .ok_or_else(|| format!("invalid transaction identifier: \"{id}\""))?;
                if tx.lock().unwrap().aborted {
                    return Err(format!("cannot join transaction \"{id}\": it was aborted"));
                }
                self.transaction = Some(Participant::new(tx));
            }
            Command::Commit | Command::Rollback => {
                let participant = self.transaction.take().ok_or("no active transaction")?;
                if matches!(command, Command::Commit) {
                    participant.commit(&self.committed)?;
                }
            }
            Command::Sql(action, settings, current_null_order, lookups) => {
                if self
                    .transaction
                    .as_ref()
                    .is_some_and(|tx| tx.lock().aborted)
                {
                    return Err("transaction is aborted".into());
                }
                // Batches parse up front, but settings are stable only within a statement.
                if let Some(value) = current_null_order {
                    value.get_or_init(|| self.default_null_order);
                }
                if let Some(value) = settings {
                    self.init_settings(&value);
                }
                return self
                    .execute_action(*action, lookups)
                    .inspect_err(|_| self.abort());
            }
        }
        Ok(Output::default())
    }

    pub(super) fn with_catalog<T>(
        &mut self,
        read_only: bool,
        run: impl FnOnce(&mut Catalog, Option<&mut Option<super::query::PendingAppend>>) -> Result<T>,
    ) -> Result<T> {
        let Some(tx) = &mut self.transaction else {
            if read_only && Arc::strong_count(&self.committed) > 1 {
                // Keep a consistent view without locking out other connections during evaluation.
                let mut snapshot = self.committed.lock().unwrap().clone();
                return run(&mut snapshot, None);
            }
            return run(&mut self.committed.lock().unwrap(), None);
        };
        let mut state = tx.lock();
        let tx = &mut *state;
        if tx.aborted {
            return Err("transaction is aborted".into());
        }
        if read_only && let Some(batch) = tx.pending.take() {
            batch
                .flush(&mut tx.working)
                .inspect_err(|_| tx.aborted = true)?;
        }
        run(&mut tx.working, Some(&mut tx.pending)).inspect_err(|_| tx.aborted = true)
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
            {
                let tx = db.transaction.as_ref().unwrap().lock();
                assert!(Arc::ptr_eq(&tx.base.tables["t"], &tx.working.tables["t"]));
            }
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

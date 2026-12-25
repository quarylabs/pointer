use super::{Catalog, Output, Parser, Result, Session, query::Statement};
use std::sync::Arc;

pub(super) enum Command {
    Prepared(super::prepared::Action),
    Begin,
    Commit,
    Rollback,
    Sql(Statement, Option<Arc<std::sync::OnceLock<i32>>>),
}

impl Parser {
    pub(super) fn command(&mut self) -> Result<Command> {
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
            return self.sql_command();
        };
        self.keyword("transaction");
        Ok(command)
    }

    pub(super) fn sql_command(&mut self) -> Result<Command> {
        Ok(Command::Sql(self.statement()?, self.current_threads.take()))
    }
}

pub(super) struct Transaction {
    base: Catalog,
    working: Catalog,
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
        for (name, base) in &self.base.views {
            if self
                .working
                .views
                .get(name)
                .is_some_and(|v| Arc::ptr_eq(v, base))
            {
                continue;
            }
            if !next
                .views
                .remove(name)
                .is_some_and(|v| Arc::ptr_eq(&v, base))
            {
                return Err("transaction conflict: view changed".into());
            }
        }
        for (name, view) in self.working.views {
            if self
                .base
                .views
                .get(&name)
                .is_some_and(|v| Arc::ptr_eq(v, &view))
            {
                continue;
            }
            if next.views.insert(name, view).is_some() {
                return Err("transaction conflict: view created".into());
            }
        }
        if next.views.keys().any(|name| next.tables.contains_key(name)) {
            return Err("transaction conflict: relation created".into());
        }
        // Disjoint replacements can each bind in isolation but form a cycle together.
        for (name, view) in &next.views {
            if !committed
                .views
                .get(name)
                .is_some_and(|old| Arc::ptr_eq(old, view))
            {
                next.check_view_cycle(name, view)?;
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
            transaction: None,
            prepared: Default::default(),
        }
    }

    pub(super) fn commands(&mut self, sql: &str) -> Result<Vec<Command>> {
        Self::parse(sql).inspect_err(|_| self.abort())
    }

    fn abort(&mut self) {
        if let Some(tx) = &mut self.transaction {
            tx.aborted = true;
        }
    }

    pub(super) fn run(&mut self, command: Command) -> Result<Output> {
        match command {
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
                let base = self.committed.lock().unwrap().clone();
                self.transaction = Some(Transaction {
                    working: base.clone(),
                    base,
                    aborted: false,
                });
            }
            Command::Commit | Command::Rollback => {
                let tx = self.transaction.take().ok_or("no active transaction")?;
                if matches!(command, Command::Commit) && !tx.aborted {
                    tx.publish(&mut self.committed.lock().unwrap())?;
                }
            }
            Command::Sql(stmt, current_threads) => {
                // Batches parse up front, but settings are stable only within a statement.
                if let Some(value) = current_threads {
                    value.get_or_init(|| self.committed.lock().unwrap().threads.count());
                }
                let Some(tx) = &mut self.transaction else {
                    if matches!(stmt, Statement::Read(_)) && Arc::strong_count(&self.committed) > 1
                    {
                        // Keep a consistent view without locking out other connections during evaluation.
                        let mut snapshot = self.committed.lock().unwrap().clone();
                        return snapshot.run(stmt);
                    }
                    return self.committed.lock().unwrap().run(stmt);
                };
                if tx.aborted {
                    return Err("transaction is aborted".into());
                }
                return tx.working.run(stmt).inspect_err(|_| self.abort());
            }
        }
        Ok(Output::default())
    }
}

use super::{Catalog, Expr, Parser, Result, StoredTable, Value};
use crate::query::{GroupKey, Statement};
use crate::{Token, Type};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

// Object identities survive snapshot copies, not DROP and re-creation.
pub(super) fn next_oid() -> i32 {
    static NEXT: AtomicI32 = AtomicI32::new(3);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
pub(super) struct Entry {
    name: String,
    column: String,
    oid: i32,
}

#[derive(Clone)]
pub(super) struct Index {
    pub(super) slot: usize,
    names: HashMap<String, Entry>,
    // Stable IDs in scan order, not offsets into the compacted row buffer.
    postings: Arc<HashMap<GroupKey, Vec<u64>>>,
}

impl Index {
    fn entries(
        slot: usize,
        rows: &[crate::Row],
        ids: impl Iterator<Item = u64>,
    ) -> impl Iterator<Item = (GroupKey, u64)> {
        rows.iter().zip(ids).filter_map(move |(row, id)| {
            let value = &row[slot];
            (!matches!(value, Value::Null)).then(|| (key(value), id))
        })
    }

    pub(super) fn extend(&mut self, rows: &[crate::Row], ids: impl Iterator<Item = u64>) {
        if rows.is_empty() {
            return;
        }
        let postings = Arc::make_mut(&mut self.postings);
        for (key, id) in Self::entries(self.slot, rows, ids) {
            postings.entry(key).or_default().push(id);
        }
    }
}

fn key(value: &Value) -> GroupKey {
    GroupKey::new(value)
}

impl Parser {
    pub(in crate::query) fn create_index(&mut self) -> Result<Statement> {
        let optional = self.keyword("if");
        if optional {
            self.require("not")?;
            self.require("exists")?;
        }
        let name = self.declared_name()?;
        self.require("on")?;
        let table = self.ident()?;
        self.expect(Token::LParen)?;
        let column = self.declared_name()?;
        self.expect(Token::RParen)?;
        Ok(Statement::CreateIndex(name, table, column, optional))
    }
}

fn identifier(name: &str) -> String {
    // Also quote IF: CREATE INDEX would parse it as the start of IF NOT EXISTS.
    const RESERVED: &str = "ALL ANALYSE ANALYZE AND ANY ARRAY AS ASC ASYMMETRIC BOTH CASE CAST CHECK COLLATE
        COLUMN CONSTRAINT CREATE DEFAULT DEFERRABLE DESC DESCRIBE DISTINCT DO ELSE END EXCEPT FALSE FETCH FOR
        FOREIGN FROM GROUP HAVING IF IN INITIALLY INTERSECT INTO LAMBDA LATERAL LEADING LIMIT MATCH_RECOGNIZE
        NOT NULL OFFSET ON ONLY OR ORDER PIVOT PIVOT_LONGER PIVOT_WIDER PLACING PRIMARY QUALIFY REFERENCES
        RETURNING SELECT SHOW SOME SUMMARIZE SYMMETRIC TABLE THEN TO TRAILING TRUE UNION UNIQUE UNPIVOT USING
        VARIADIC WHEN WHERE WINDOW WITH";
    if name.is_empty()
        || name.starts_with(|c: char| c.is_ascii_digit())
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || RESERVED
            .split_whitespace()
            .any(|w| name.eq_ignore_ascii_case(w))
    {
        format!("\"{}\"", name.replace('"', "\"\""))
    } else {
        name.to_owned()
    }
}

impl Catalog {
    pub(in crate::query) fn index_catalog(&self) -> super::Table {
        use Type::{Bool, Int as Id, Text};
        let columns = [
            ("database_name", Text),
            ("database_oid", Id),
            ("schema_name", Text),
            ("schema_oid", Id),
            ("index_name", Text),
            ("index_oid", Id),
            ("table_name", Text),
            ("table_oid", Id),
            ("comment", Text),
            ("tags", Text),
            ("is_unique", Bool),
            ("is_primary", Bool),
            ("expressions", Text),
            ("sql", Text),
        ];
        let (names, types) = columns.into_iter().map(|(n, t)| (n.to_owned(), t)).unzip();
        let mut rows = Vec::new();
        for table in self.tables.values() {
            for index in &table.indexes {
                for entry in index.names.values() {
                    let column = identifier(&entry.column);
                    let sql = format!(
                        "CREATE INDEX {} ON {}({column});",
                        identifier(&entry.name),
                        identifier(&table.display_name)
                    );
                    rows.push(vec![
                        Value::Text("memory".into()),
                        Value::Int(1),
                        Value::Text("main".into()),
                        Value::Int(2),
                        Value::Text(entry.name.clone()),
                        Value::Int(entry.oid),
                        Value::Text(table.display_name.clone()),
                        Value::Int(table.oid),
                        Value::Null,
                        Value::Text("{}".into()),
                        Value::Bool(false),
                        Value::Bool(false),
                        Value::Text(format!("[{column}]")),
                        Value::Text(sql),
                    ]);
                }
            }
        }
        super::Table {
            types,
            data: super::Output { names, rows },
        }
    }

    pub(in crate::query) fn add_index(
        &mut self,
        name: String,
        table: String,
        column: String,
        optional: bool,
    ) -> Result<()> {
        let stored = self
            .tables
            .get(&table)
            .ok_or_else(|| format!("unknown table {table}"))?;
        let slot = stored.slot(&column.to_ascii_lowercase())?;
        let key = name.to_ascii_lowercase();

        if self
            .tables
            .values()
            .any(|t| t.indexes.iter().any(|i| i.names.contains_key(&key)))
        {
            return if optional {
                Ok(())
            } else {
                Err(format!("index {name} already exists"))
            };
        }
        let stored = Arc::make_mut(self.tables.get_mut(&table).unwrap());
        let entry = Entry {
            name,
            column,
            oid: next_oid(),
        };
        if let Some(index) = stored.indexes.iter_mut().find(|i| i.slot == slot) {
            index.names.insert(key, entry);
        } else {
            let mut postings = HashMap::<GroupKey, Vec<u64>>::new();
            let ids = stored.versions().iter().map(|v| v.0);
            for (key, id) in Index::entries(slot, &stored.table.data.rows, ids) {
                if postings.len() == postings.capacity() && !postings.contains_key(&key) {
                    postings
                        .try_reserve(1)
                        .map_err(|_| "not enough memory for index")?;
                }
                let list = postings.entry(key).or_default();
                list.try_reserve(1)
                    .map_err(|_| "not enough memory for index")?;
                list.push(id);
            }
            stored.indexes.push(Index {
                slot,
                names: HashMap::from([(key, entry)]),
                postings: Arc::new(postings),
            });
        }
        stored.schema = Arc::new(());
        Ok(())
    }

    pub(in crate::query) fn drop_index(&mut self, name: String, optional: bool) -> Result<()> {
        if let Some(table) = self
            .tables
            .values_mut()
            .find(|t| t.indexes.iter().any(|i| i.names.contains_key(&name)))
        {
            let stored = Arc::make_mut(table);
            stored.indexes.retain_mut(|i| {
                i.names.remove(&name);
                !i.names.is_empty()
            });
            stored.schema = Arc::new(());
        } else if !optional {
            return Err(format!("unknown index {name}"));
        }
        Ok(())
    }

    // Concurrent transactions may create the same name on different tables.
    pub(crate) fn validate_index_names(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for name in self
            .tables
            .values()
            .flat_map(|t| &t.indexes)
            .flat_map(|i| i.names.keys())
        {
            if !seen.insert(name) {
                return Err("transaction conflict: duplicate index name".into());
            }
        }
        Ok(())
    }
}

fn constant(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) => true,
        Expr::Binary(l, _, r) => constant(l) && constant(r),
        Expr::Neg(x) | Expr::Cast(x, ..) => constant(x),
        _ => false,
    }
}

impl StoredTable {
    pub(super) fn rename_index_column(&mut self, slot: usize, name: &str) {
        for index in &mut self.indexes {
            if index.slot == slot {
                for entry in index.names.values_mut() {
                    name.clone_into(&mut entry.column);
                }
            }
        }
    }

    pub(in crate::query) fn index_definitions(&self) -> Vec<(String, String)> {
        self.indexes
            .iter()
            .flat_map(|index| index.names.values())
            .map(|entry| (entry.name.clone(), entry.column.clone()))
            .collect()
    }

    pub(super) fn rebuild_indexes(&mut self) {
        for index in &mut self.indexes {
            index.postings = Default::default();
            index.extend(
                &self.table.data.rows,
                self.versions.get().unwrap().iter().map(|v| v.0),
            );
        }
    }

    pub(in crate::query) fn scan_candidates(&self, mut filter: &Expr) -> Option<Vec<usize>> {
        // matches_filter short-circuits left to right. Recheck the full predicate on candidates.
        while let Expr::And(left, _) = filter {
            filter = left;
        }
        self.lookup(filter)
    }

    // None means scan, including when evaluation might otherwise hide a type error.
    pub(in crate::query) fn lookup(&self, filter: &Expr) -> Option<Vec<usize>> {
        let Expr::Binary(left, Token::Eq, right) = filter else {
            return None;
        };
        let (slot, expr) = match (&**left, &**right) {
            (Expr::Slot(slot), expr) | (expr, Expr::Slot(slot)) if constant(expr) => (*slot, expr),
            _ => return None,
        };
        let index = self.indexes.iter().find(|i| i.slot == slot)?;
        let value = expr.eval(&[]).ok()?;
        let ty = self.table.types[slot];
        // Floating comparisons round wide integers, unlike exact integer postings.
        if matches!(ty.common(value.ty()), Type::Mixed | Type::TextList)
            || matches!(
                (ty, value.ty()),
                (Type::BigInt | Type::HugeInt, Type::Float | Type::Double)
                    | (Type::Float | Type::Double, Type::BigInt | Type::HugeInt)
            )
        {
            return None;
        }
        let versions = self.versions();
        let positions: Vec<_> = index
            .postings
            .get(&key(&value))
            .into_iter()
            .flatten()
            .map(|id| {
                versions
                    .binary_search_by_key(id, |v| v.0)
                    .expect("live indexed row")
            })
            .collect();
        #[cfg(test)]
        LAST_PROBE.set(Some(positions.len()));
        Some(positions)
    }
}

#[cfg(test)]
thread_local! {
    static LAST_PROBE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::{LAST_PROBE, key};
    use crate::{Session, Value};

    fn check(db: &mut Session, sql: &str, candidates: Option<usize>) -> Vec<crate::Row> {
        LAST_PROBE.set(None);
        let rows = db.execute_one(sql).unwrap().rows;
        assert_eq!(LAST_PROBE.take(), candidates, "{sql}");
        rows
    }

    fn compare(db: &mut Session, k: i32, count: usize) {
        let indexed = check(db, &format!("select * from t where k={k}"), Some(count));
        assert_eq!(
            indexed,
            check(db, &format!("select * from t where k+0={k}"), None)
        );
    }

    #[test]
    fn upsert_and_restart_keep_index_entries_current() {
        let mut db = Session::default().load_temporary().unwrap();
        db.execute(
            "create table t(id int primary key, k int); insert into t values (1,7);
            create index idx on t(k); insert into t values (1,8),(2,8)
            on conflict(id) do update set k=excluded.k",
        )
        .unwrap();
        compare(&mut db, 7, 0);
        compare(&mut db, 8, 2);
        let mut db = db.restart().unwrap();
        compare(&mut db, 8, 2);
        db.execute("drop index idx").unwrap();
    }

    #[test]
    fn floating_comparison_of_wide_keys_matches_scan() {
        let mut db = Session::default();
        db.execute("create table t(k bigint); insert into t values (9007199254740993); create index idx on t(k)").unwrap();
        let rows = check(
            &mut db,
            "select * from t where k=cast(9007199254740992 as double)",
            None,
        );
        assert_eq!(rows.len(), 1);
        check(&mut db, "select * from t where k=9007199254740992", Some(0));
    }

    #[test]
    fn overlapping_index_names_share_rows_and_postings_until_a_write() {
        use std::sync::Arc;
        let mut db = Session::default();
        db.execute("create table t(k int); insert into t values (7),(7); create index a on t(k)")
            .unwrap();
        let before = db.committed.lock().unwrap().tables["t"].clone();
        let mut reader = db.connect();
        reader.execute("begin").unwrap();
        db.execute("create index b on t(k)").unwrap();
        {
            let catalog = db.committed.lock().unwrap();
            let after = &catalog.tables["t"];
            assert_eq!(after.indexes.len(), 1);
            assert_eq!(after.indexes[0].names.len(), 2);
            assert!(Arc::ptr_eq(&before.table, &after.table));
            assert!(Arc::ptr_eq(&before.versions, &after.versions));
            assert!(Arc::ptr_eq(
                &before.indexes[0].postings,
                &after.indexes[0].postings
            ));
        }
        db.execute("drop index a; insert into t values (7)")
            .unwrap();
        compare(&mut db, 7, 3);
        compare(&mut reader, 7, 2);
        db.execute("drop index b").unwrap();
        assert_eq!(check(&mut db, "select * from t where k=7", None).len(), 3);
        compare(&mut reader, 7, 2);
    }

    #[test]
    fn leading_equality_probes_and_rechecks_remaining_filters() {
        let mut db = Session::default();
        db.execute("create table t(k int, v int); insert into t values (7,14),(7,1),(8,16); create index a on t(k)").unwrap();
        let sql = "select * from t where k=2*3+1 and v=2*k";
        let rows = check(&mut db, sql, Some(2));
        assert_eq!(rows, [vec![Value::Int(7), Value::Int(14)]]);
        assert_eq!(
            rows,
            check(&mut db, "select * from t where k+0=7 and v=2*k", None)
        );
        assert!(
            db.execute("select * from t where cast('bad' as int)=0 and k=9")
                .is_err()
        );
        db.execute("delete from t where k=7 and v=1").unwrap();
        compare(&mut db, 7, 1);
    }

    #[test]
    fn live_ids_duplicates_and_failed_writes() {
        let mut db = Session::default();
        db.execute(
            "create table t(k int, v int); insert into t values (2,0),(2,1),(null,2),(3,3);
                    delete from t where v=0; insert into t values (2,4); create index idx on t(k)",
        )
        .unwrap();
        compare(&mut db, 2, 2);
        assert_eq!(
            db.committed.lock().unwrap().tables["t"].indexes[0].postings[&key(&Value::Int(2))],
            [1, 4]
        );
        db.execute(
            "insert into t values (2,5); update t set k=2 where k=3; delete from t where v=1",
        )
        .unwrap();
        compare(&mut db, 2, 3);
        compare(&mut db, 3, 0);
        assert!(db.execute("insert into t values (2,6),('bad',7)").is_err());
        assert!(db.execute("update t set k=cast('bad' as int)").is_err());
        compare(&mut db, 2, 3);
        db.execute("delete from t where k=2").unwrap();
        compare(&mut db, 2, 0);
        assert_eq!(
            check(&mut db, "select * from t where k is null", None).len(),
            1
        );
    }

    #[test]
    fn only_accepted_inserts_and_update_from_images_are_indexed() {
        let mut db = Session::default();
        db.execute(
            "create table t(id int primary key, k int);
             insert into t values (1,7);
             create index idx on t(k);
             insert into t values (1,9),(2,7),(2,9) on conflict do nothing;
             insert into t select * from t on conflict do nothing",
        )
        .unwrap();
        compare(&mut db, 7, 2);
        compare(&mut db, 9, 0);
        db.execute("insert into t select id+2,k from t").unwrap();
        compare(&mut db, 7, 4);
        db.execute("update t set k=s.k+2 from t s where t.id=s.id+2")
            .unwrap();
        compare(&mut db, 7, 2);
        compare(&mut db, 9, 2);
        assert!(
            db.execute("update t set id=s.id,k=5 from t s where t.id=s.id+2")
                .is_err()
        );
        compare(&mut db, 5, 0);
        compare(&mut db, 9, 2);
    }

    #[test]
    fn transaction_edits_match_appended_keys_and_report_counts() {
        let mut db = Session::default();
        db.execute(
            "create table t(k int, v int); insert into t values (1,0); create index a on t(k)",
        )
        .unwrap();
        for (sql, remaining) in [
            ("update t set k=2 where k=1", 2),
            ("delete from t where k=1", 0),
        ] {
            db.execute("begin; insert into t values (1,1)").unwrap();
            assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Value::BigInt(2)]]);
            compare(&mut db, 1, 0);
            compare(&mut db, 2, remaining);
            db.execute("rollback").unwrap();
        }
        db.execute("begin; insert into t values (1,1)").unwrap();
        assert!(db.execute("alter table t drop column k").is_err());
        db.execute("rollback").unwrap();
        compare(&mut db, 1, 1);
    }

    #[test]
    fn returning_errors_leave_indexed_keys_unchanged() {
        let mut db = Session::default();
        db.execute("create table t(k int, v varchar); insert into t values (1,'2'),(1,'bad'); create index idx on t(k)").unwrap();
        assert!(
            db.execute("update t set k=3 where k=1 returning cast(v as int)")
                .is_err()
        );
        compare(&mut db, 1, 2);
        compare(&mut db, 3, 0);
        assert_eq!(
            db.execute_one("update t set k=3 where k=1 returning k")
                .unwrap()
                .rows,
            [vec![Value::Int(3)], vec![Value::Int(3)]]
        );
        compare(&mut db, 1, 0);
        compare(&mut db, 3, 2);
    }

    #[test]
    fn self_copy_appends_duplicate_postings() {
        let mut db = Session::default();
        db.execute(
            "create table t(k int); insert into t values (7),(7),(8);
             create index idx on t(k); insert into t select * from t",
        )
        .unwrap();
        compare(&mut db, 7, 4);
        compare(&mut db, 8, 2);
    }

    #[test]
    fn both_zero_signs_share_a_bucket() {
        for ty in ["real", "double"] {
            let mut db = Session::default();
            db.execute(&format!("create table t(k {ty}); insert into t values (0.0),(-0.0),(1.0); create index idx on t(k)")).unwrap();
            for n in ["0.0", "-0.0"] {
                let rows = check(
                    &mut db,
                    &format!("select * from t where cast({n} as {ty})=k"),
                    Some(2),
                );
                assert_eq!(rows, check(&mut db, "select * from t where k+0=0", None));
            }
        }
    }

    #[test]
    fn named_keys_follow_schema_and_reject_unsupported_definitions() {
        let mut db = Session::default();
        db.execute("create table t(s varchar, b boolean); insert into t values ('a', true), ('b',false), ('a',null)").unwrap();
        for ddl in [
            "create unique index i on t(s)",
            "create index i on t(s,b)",
            "create index i on t(missing)",
        ] {
            assert!(db.execute(ddl).is_err());
        }
        db.execute(
            "create index i on t(s); create index if not exists i on t(b); create index j on t(b);
                    alter table t rename column s to label; alter table t rename to u",
        )
        .unwrap();
        assert_eq!(
            check(&mut db, "select * from u a where a.label='a'", Some(2)),
            check(&mut db, "select * from u where true and label='a'", None)
        );
        check(&mut db, "select * from u where b=false", Some(1));
        assert!(db.execute("alter table u alter label type int").is_err());
        db.execute("drop index i; drop index if exists i").unwrap();
        check(&mut db, "select * from u where label='a'", None);
    }

    #[test]
    fn snapshot_rollback_conflict_and_disjoint_merge() {
        let mut a = Session::default();
        a.execute("create table t(k int); insert into t values (1),(2); create index idx on t(k)")
            .unwrap();
        let mut b = a.connect();
        a.execute("begin; delete from t where k=1; insert into t values (2)")
            .unwrap();
        compare(&mut a, 2, 2);
        compare(&mut b, 2, 1);
        a.execute("rollback; begin; update t set k=3 where k=1; insert into t values (3)")
            .unwrap();
        b.execute("delete from t where k=2; insert into t values (4)")
            .unwrap();
        compare(&mut a, 2, 1);
        a.execute("commit").unwrap();
        compare(&mut b, 3, 2);
        compare(&mut b, 4, 1);
        compare(&mut b, 2, 0);
        a.execute("begin; update t set k=9 where k=3").unwrap();
        b.execute("delete from t where k=3").unwrap();
        assert!(a.execute("commit").is_err());
        compare(&mut a, 9, 0);
        compare(&mut a, 3, 0);
    }

    #[test]
    fn names_schema_and_transactional_ddl() {
        let mut a = Session::default();
        a.execute("create table t(x int,k int); create table u(k int); insert into t values (1,2)")
            .unwrap();
        let mut b = a.connect();
        a.execute("begin; create index idx on t(k)").unwrap();
        compare(&mut a, 2, 1);
        check(&mut b, "select * from t where k=2", None);
        b.execute("create index idx on u(k)").unwrap();
        assert!(a.execute("commit").is_err());
        assert!(a.execute("create index idx on t(k)").is_err());
        a.execute("drop index idx; create index idx on t(k); alter table t drop x; begin; drop index idx; rollback").unwrap();
        compare(&mut a, 2, 1);
        assert!(a.execute("alter table t drop k").is_err());
        a.execute("drop table t; create index idx on u(k); drop index idx")
            .unwrap();
    }
}

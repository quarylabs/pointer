use pointer::{Session, Value};

fn rows(db: &mut Session) -> Vec<Vec<Value>> {
    db.execute_one("select * from t").unwrap().rows
}

#[test]
fn snapshots_include_catalog_and_are_refreshed_only_after_transaction_end() {
    let mut a = Session::default();
    a.execute(
        "create table t(i int); insert into t values (1); begin transaction;
               alter table t add j int default 3; insert into t(i) values (2)",
    )
    .unwrap();
    let mut b = a.connect();
    b.execute_one("begin").unwrap();
    assert_eq!(rows(&mut b), [vec![Value::Int(1)]]);
    a.execute_one("commit transaction").unwrap();
    assert_eq!(rows(&mut b), [vec![Value::Int(1)]]);
    b.execute_one("commit").unwrap();
    assert_eq!(
        rows(&mut b),
        [
            vec![Value::Int(1), Value::Int(3)],
            vec![Value::Int(2), Value::Int(3)]
        ]
    );
    b.execute("begin; alter table t rename to u; create table t(k int); rollback transaction")
        .unwrap();
    assert_eq!(rows(&mut b), rows(&mut a));
    assert!(b.execute_one("select * from u").is_err());
    assert!(Session::default().execute_one("select * from t").is_err());
}

#[test]
fn concurrent_changes_follow_row_identity_and_rebase_private_appends() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create table t as select range as i from range(3); begin")
        .unwrap();
    b.execute("begin; delete from t where i=0; insert into t values (4)")
        .unwrap();
    a.execute("update t set i=10 where i=1; insert into t values (5); commit")
        .unwrap();
    assert_eq!(
        rows(&mut b),
        [
            vec![Value::BigInt(1)],
            vec![Value::BigInt(2)],
            vec![Value::BigInt(4)]
        ]
    );
    b.execute_one("commit").unwrap();
    assert_eq!(rows(&mut a), [10, 2, 5, 4].map(|i| vec![Value::BigInt(i)]));
    a.execute("begin; delete from t where i=5").unwrap();
    b.execute("update t set i=9 where i=4").unwrap();
    a.execute_one("commit").unwrap();
    assert_eq!(rows(&mut b), [10, 2, 9].map(|i| vec![Value::BigInt(i)]));
}

#[test]
fn conflicts_never_publish_part_of_a_transaction() {
    for other in [
        "update t set i=1",
        "delete from t",
        "alter table t add x int",
        "drop table t",
        "drop table t; create table t(i int); insert into t values (1)",
    ] {
        let mut a = Session::default();
        let mut b = a.connect();
        a.execute(
            "create table t(i int); insert into t values (1);
                   create table guard(i int); begin; insert into guard values (3);
                   update t set i=2",
        )
        .unwrap();
        b.execute(other).unwrap();
        assert!(
            a.execute_one("commit").unwrap_err().contains("conflict"),
            "{other}"
        );
        assert!(
            b.execute_one("select * from guard")
                .unwrap()
                .rows
                .is_empty()
        );
        assert!(a.execute_one("rollback").is_err());
    }
}

#[test]
fn rollback_disconnect_and_aborted_commit_discard_only_private_changes() {
    let mut a = Session::default();
    a.execute("create table t(i int)").unwrap();
    for failure in ["begin", "select 'bad'::int", "invalid sql"] {
        let mut b = a.connect();
        b.execute("begin; insert into t values (42)").unwrap();
        assert!(b.execute_one(failure).is_err());
        assert!(b.execute_one("select 1").unwrap_err().contains("aborted"));
        b.execute_one("commit").unwrap();
        assert!(rows(&mut a).is_empty());
    }
    a.connect()
        .execute("begin; insert into t values (42)")
        .unwrap();
    assert!(rows(&mut a).is_empty());
    assert!(a.execute_one("commit").is_err());
    assert!(a.execute_one("begin; commit").is_err());
    assert!(a.execute_one("rollback").is_err());
}

#[test]
fn no_op_writes_do_not_conflict_with_schema_changes() {
    for local_no_op in [false, true] {
        let mut a = Session::default();
        let mut b = a.connect();
        a.execute("create table t(i int); begin; create table marker(i int)")
            .unwrap();
        let noop = "delete from t where i=0; update t set i=2; insert into t select * from t";
        if local_no_op {
            a.execute(noop).unwrap();
            b.execute_one("drop table t").unwrap();
        } else {
            a.execute_one("drop table t").unwrap();
            b.execute(noop).unwrap();
        }
        a.execute_one("commit").unwrap();
        b.execute_one("select * from marker").unwrap();
        assert!(b.execute_one("select * from t").is_err());
    }
}

#[test]
fn deleted_row_identity_is_not_reused_across_overlapping_snapshots() {
    let mut a = Session::default();
    let mut b = a.connect();
    let mut c = a.connect();
    a.execute("create table t(i int); begin; insert into t values (10)")
        .unwrap();
    b.execute_one("insert into t values (20)").unwrap();
    c.execute("begin; update t set i=30").unwrap();
    b.execute_one("delete from t").unwrap();
    a.execute_one("commit").unwrap();
    assert!(c.execute_one("commit").is_err());
    assert_eq!(rows(&mut b), [vec![Value::Int(10)]]);
}

#[test]
fn snapshot_starts_at_first_access_not_begin() {
    for (before, pinned) in [
        ("", false),
        ("select 1; values (2); set variable n=3", false),
        ("prepare p as select 1", false),
        ("with c as (select 1) select * from c", false),
        (
            "with c as (select current_setting('immediate_transaction_mode')) select 1",
            false,
        ),
        (
            "with c as (select current_setting('immediate_transaction_mode')) select * from c",
            true,
        ),
        ("with c as (select getvariable('x')) select 1", false),
        (
            "with c as (select current_setting('integer_division')) select 1",
            false,
        ),
        ("with c as (select getvariable('x')) select * from c", true),
        (
            "with c as (select current_setting('integer_division')) select * from c",
            true,
        ),
        ("with c as (select * from t) select 1", false),
        ("with c as (select * from t) select * from c", true),
        ("with c as (select 1+1) select * from c", true),
        ("set integer_division=true", false),
        ("select current_setting('integer_division')", true),
        ("prepare p as select 1/2", true),
        ("select 1 as i order by abs(i)", true),
        ("prepare p as select random()", true),
        ("select case when true then random() end", true),
        ("set variable n=1; select $n", false),
        ("select getvariable('n')", true),
        ("prepare p as select $1; execute p(1+1)", true),
        (
            "select case when i=1 then 2 end from (values (1)) v(i)",
            false,
        ),
        ("set variable n = (select i from t)", true),
        ("select * from range(1)", true),
        ("select 1+1", true),
        ("select -(1)", false),
        ("select -null", true),
        ("prepare p as select * from t", true),
        ("show tables", true),
        ("select * from t", true),
    ] {
        let mut writer = Session::default();
        let mut reader = writer.connect();
        writer
            .execute("create table t(i int); insert into t values(1)")
            .unwrap();
        reader.execute(&format!("begin; {before}")).unwrap();
        writer
            .execute("begin; insert into t values(2); commit")
            .unwrap();
        let first = rows(&mut reader);
        assert_eq!(first.len(), if pinned { 1 } else { 2 }, "{before}");
        writer.execute_one("insert into t values(3)").unwrap();
        assert_eq!(rows(&mut reader), first);
        reader.execute_one("commit").unwrap();
        assert_eq!(rows(&mut reader).len(), 3);
    }
}

#[test]
fn first_write_uses_the_latest_committed_schema_and_rows() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("begin; commit; begin; rollback; begin").unwrap();
    b.execute("create table t(i int); insert into t values(1)")
        .unwrap();
    a.execute("update t set i=2").unwrap();
    assert_eq!(rows(&mut b), [vec![Value::Int(1)]]);
    a.execute_one("commit").unwrap();
    assert_eq!(rows(&mut b), [vec![Value::Int(2)]]);
}

fn mode(db: &mut Session) -> Value {
    db.execute_one("select current_setting('IMMEDIATE_TRANSACTION_MODE')")
        .unwrap()
        .rows[0][0]
        .clone()
}

#[test]
fn immediate_mode_is_shared_but_session_overrides_are_private() {
    let mut a = Session::default();
    let mut b = a.connect();
    assert_eq!(mode(&mut a), Value::Bool(false));
    a.execute("begin; set immediate_transaction_mode=true; rollback")
        .unwrap();
    assert_eq!(mode(&mut b), Value::Bool(true));
    b.execute_one("set session immediate_transaction_mode to false")
        .unwrap();
    assert_eq!(mode(&mut b), Value::Bool(false));
    assert_eq!(mode(&mut b.connect()), Value::Bool(true));
    assert_eq!(mode(&mut Session::default()), Value::Bool(false));
    b.execute_one("reset session immediate_transaction_mode")
        .unwrap();
    assert_eq!(mode(&mut b), Value::Bool(true));
    b.execute("set session immediate_transaction_mode='yes'; reset immediate_transaction_mode")
        .unwrap();
    assert_eq!(mode(&mut b), Value::Bool(true));
    assert_eq!(mode(&mut a), Value::Bool(false));
    b.execute_one("set session immediate_transaction_mode=default")
        .unwrap();
    assert_eq!(mode(&mut b), Value::Bool(false));
}

#[test]
fn begin_samples_mode_once_even_if_another_connection_changes_it() {
    let mut writer = Session::default();
    let mut reader = writer.connect();
    writer.execute("create table t(i int); insert into t values(1); set global immediate_transaction_mode=true").unwrap();
    reader.execute_one("begin").unwrap();
    writer
        .execute("reset global immediate_transaction_mode; insert into t values(2)")
        .unwrap();
    assert_eq!(rows(&mut reader), [vec![Value::Int(1)]]);
    assert_eq!(mode(&mut reader), Value::Bool(false));
    reader.execute("commit; begin").unwrap();
    writer
        .execute("set immediate_transaction_mode=true; insert into t values(3)")
        .unwrap();
    assert_eq!(rows(&mut reader).len(), 3);
    reader
        .execute("rollback; set session immediate_transaction_mode=false; begin")
        .unwrap();
    writer.execute_one("insert into t values(4)").unwrap();
    assert_eq!(rows(&mut reader).len(), 4);
}

#[test]
fn mode_lookups_follow_statement_order_and_reject_invalid_values() {
    let mut db = Session::default();
    let out = db
        .execute(
            "prepare p as select current_setting('immediate_transaction_mode');
        pragma immediate_transaction_mode=on; execute p;
        set immediate_transaction_mode=null; execute p;
        set immediate_transaction_mode=default; execute p",
        )
        .unwrap();
    assert_eq!(out[2].rows, [vec![Value::Bool(true)]]);
    assert_eq!(out[4].rows, [vec![Value::Null]]);
    assert_eq!(out[6].rows, [vec![Value::Bool(false)]]);
    for sql in [
        "set immediate_transaction_mode='invalid'",
        "set local immediate_transaction_mode=true",
    ] {
        assert!(db.execute_one(sql).is_err());
    }
    assert_eq!(mode(&mut db), Value::Bool(false));
}

#[test]
fn restart_keeps_shared_mode_and_the_main_connections_override() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute("set immediate_transaction_mode=1; set session immediate_transaction_mode=off")
        .unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(mode(&mut db), Value::Bool(false));
    assert_eq!(mode(&mut db.connect()), Value::Bool(true));
    assert_eq!(mode(&mut db.load_temporary().unwrap()), Value::Bool(false));
}

use pointer::{Session, Value};

fn rows(db: &mut Session) -> Vec<Vec<Value>> {
    db.execute_one("select * from t").unwrap().rows
}

#[test]
fn batch_runs_only_complete_statements_before_a_syntax_error() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    let mut observer = db.connect();
    let sql = "insert into t values (1); select 1 + ; insert into t values (2)";
    assert!(db.execute_one(sql).is_err());
    assert!(rows(&mut observer).is_empty());
    assert!(db.execute(sql).is_err());
    assert_eq!(rows(&mut observer), [vec![Value::Int(1)]]);
    assert!(db.execute("insert into t values (3) select 1").is_err());
    assert_eq!(rows(&mut db), rows(&mut observer));
    assert_eq!(rows(&mut db), [vec![Value::Int(1)]]);
}

#[test]
fn ordered_insert_with_membership_finishes_before_the_next_parse_error() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    let sql = "insert into t select first(i order by i desc)
               from (values (1),(3),(2)) v(i)
               where i in (select j from (values (1),(2)) u(j));
               select 1 + ; insert into t values (4)";
    assert!(db.execute(sql).is_err());
    assert_eq!(rows(&mut db.connect()), [vec![Value::Int(2)]]);
}

#[test]
fn batch_tokenization_precedes_execution_but_later_syntax_does_not() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    for tail in ["select 'unterminated", "/*"] {
        assert!(
            db.execute(&format!("insert into t values (1); {tail}"))
                .is_err()
        );
        assert!(rows(&mut db).is_empty());
    }
    let error = db.execute_one("select 'bad'::int").unwrap_err();
    assert_eq!(
        db.execute("select 'bad'::int; select 1 + ;").unwrap_err(),
        error
    );
}

#[test]
fn batch_syntax_error_aborts_only_the_transaction_active_at_that_point() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    let mut observer = db.connect();
    assert!(
        db.execute("begin; insert into t values (1); select 1 + ; commit")
            .is_err()
    );
    assert!(db.execute_one("select 1").unwrap_err().contains("aborted"));
    db.execute_one("rollback").unwrap();
    assert!(rows(&mut observer).is_empty());

    db.execute_one("begin").unwrap();
    assert!(
        db.execute("insert into t values (2); commit; invalid sql")
            .is_err()
    );
    assert_eq!(rows(&mut observer), [vec![Value::Int(2)]]);
    assert!(db.execute_one("rollback").is_err());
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

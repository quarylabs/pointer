use pointer::{Session, Value};

fn values(db: &mut Session) -> Vec<Value> {
    db.execute_one("select * from t order by 1")
        .unwrap()
        .rows
        .into_iter()
        .flatten()
        .collect()
}

#[test]
fn typed_replacement_resets_schema_rows_and_defaults() {
    let mut db = Session::default();
    db.execute(
        "create or replace table t(i int default 1); insert into t values (2);
                create or replace table T(k int, j int default 9)",
    )
    .unwrap();
    let empty = db.execute_one("select * from t").unwrap();
    assert_eq!(empty.names, ["k", "j"]);
    assert!(empty.rows.is_empty());
    db.execute_one("insert into t(k) values (3)").unwrap();
    assert_eq!(values(&mut db), [Value::Int(3), Value::Int(9)]);
}

#[test]
fn ctas_reads_local_rows_and_publishes_only_on_commit() {
    let mut db = Session::default();
    db.execute_one("create or replace table t as select 1 as i")
        .unwrap();
    let mut other = db.connect();
    db.execute(
        "begin; insert into t values (2);
                create or replace table t as select i as k from t where i > 1",
    )
    .unwrap();
    assert_eq!(values(&mut db), [Value::Int(2)]);
    assert_eq!(values(&mut other), [Value::Int(1)]);
    db.execute_one("rollback").unwrap();
    db.execute("begin; create or replace table t as select i as k from t; commit")
        .unwrap();
    assert_eq!(
        other.execute_one("select k from t").unwrap().rows,
        [vec![Value::Int(1)]]
    );
}

#[test]
fn replacement_reports_rows_and_preserves_declared_names() {
    let mut db = Session::default();
    db.execute_one("create table t as select 1 as i").unwrap();
    let count = db
        .execute_one("create or replace table T as select i as NewKey from t")
        .unwrap();
    assert_eq!(count.names, ["Count"]);
    assert_eq!(count.rows, [vec![Value::BigInt(1)]]);
    assert_eq!(
        db.execute_one("show tables").unwrap().rows,
        [vec![Value::Text("T".into())]]
    );
    assert_eq!(
        db.execute_one("describe t").unwrap().rows[0][0],
        Value::Text("NewKey".into())
    );
    let count = db
        .execute_one("create or replace table t as select * from t where false")
        .unwrap();
    assert_eq!(count.rows, [vec![Value::BigInt(0)]]);
    assert!(values(&mut db).is_empty());
}

#[test]
fn failed_replacements_leave_the_original_table_intact() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (7)")
        .unwrap();
    for sql in [
        "create table t(j int)",
        "create table t as select 2",
        "create or replace table if not exists t(j int)",
        "create or replace table if not exists t as select 2 as j",
        "create or replace table t(j int default 'bad')",
        "create or replace table t as select missing from t",
        "create or replace table t as select i as j, i as j from t",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
        assert_eq!(values(&mut db), [Value::Int(7)]);
    }
    db.execute("begin; create or replace table t(j int)")
        .unwrap();
    assert!(
        db.execute_one("create or replace table t as select i from t")
            .is_err()
    );
    db.execute_one("commit").unwrap();
    assert_eq!(values(&mut db), [Value::Int(7)]);
}

#[test]
fn replacement_cannot_overwrite_a_concurrent_append() {
    let mut db = Session::default();
    db.execute("create table t(i int); begin; create or replace table t(i int)")
        .unwrap();
    let mut other = db.connect();
    other.execute_one("insert into t values (8)").unwrap();
    assert!(db.execute_one("commit").is_err());
    assert_eq!(values(&mut db), [Value::Int(8)]);
}

#[test]
fn replacement_validates_new_keys_before_discarding_old_keys() {
    let mut db = Session::default();
    db.execute("create table t(i int primary key); insert into t values (1)")
        .unwrap();
    assert!(
        db.execute_one("create or replace table t(j int, primary key(missing))")
            .is_err()
    );
    assert!(db.execute_one("insert into t values (1)").is_err());
    assert_eq!(values(&mut db), [Value::Int(1)]);

    db.execute(
        "create or replace table t(i int, j int unique);
                insert into t values (1, 2), (1, 3)",
    )
    .unwrap();
    assert!(db.execute_one("insert into t values (4, 2)").is_err());
    assert_eq!(db.execute_one("select * from t").unwrap().rows.len(), 2);
}

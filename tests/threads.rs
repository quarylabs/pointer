use pointer::{Session, Value};

fn count(db: &mut Session) -> Value {
    db.execute_one("SELECT current_setting('threads')")
        .unwrap()
        .rows[0][0]
        .clone()
}

#[test]
fn settings_are_database_global_and_not_transactional() {
    let mut db = Session::default();
    let mut other = db.connect();
    let original = count(&mut db);
    other.execute_one("begin").unwrap();
    let outputs = db
        .execute(
            "begin; set global worker_threads to '3'; select current_setting('THREADS'); rollback",
        )
        .unwrap();
    assert_eq!(outputs[2].rows, [[Value::Int(3)]]);
    assert_eq!(count(&mut other), Value::Int(3));
    other.execute("pragma threads=2; commit").unwrap();
    assert_eq!(count(&mut db), Value::Int(2));
    db.execute_one("reset global worker_threads").unwrap();
    assert_eq!(count(&mut other), original);
    db.execute("set threads=1; set threads=default").unwrap();
    assert_eq!(count(&mut db), original);
}

#[test]
fn invalid_settings_preserve_the_limit() {
    let mut db = Session::default();
    db.execute_one("set threads=4").unwrap();
    for sql in [
        "set threads=0",
        "set threads to '-1'",
        "set threads=null",
        "set threads=65",
        "set threads='x'",
        "set local threads=2",
        "set unrelated=2",
        "set threads=2; reset threads",
        "select current_setting('unknown')",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
        assert_eq!(count(&mut db), Value::Int(4));
    }
    db.execute_one("begin").unwrap();
    assert!(db.execute_one("set threads=-2").is_err());
    assert!(db.execute_one("set threads=2").is_err());
    db.execute_one("rollback").unwrap();
    assert_eq!(count(&mut db), Value::Int(4));
}

#[test]
fn parallel_range_and_projection_keep_order_and_fail_atomically() {
    let mut db = Session::default();
    let sql = "select i, i * 2 from range(150001, -1, -2) t(i) where i % 3 = 0";
    db.execute_one("set threads=1").unwrap();
    let serial = db.execute_one(sql).unwrap();
    assert_eq!(serial.rows.len(), 25000);
    db.execute_one("set threads=4").unwrap();
    assert_eq!(db.execute_one(sql).unwrap().rows, serial.rows);
    db.execute_one("create table t(i int)").unwrap();
    let err = db
        .execute_one("insert into t select i::int + 2147423647 from range(70000) t(i)")
        .unwrap_err();
    assert!(err.contains("overflow"), "{err}");
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
    assert_eq!(
        db.execute_one("select count(*) from range(70000)")
            .unwrap()
            .rows,
        [[Value::BigInt(70000)]]
    );
}

#[test]
fn oversized_union_fails_before_publishing_a_table() {
    let mut db = Session::default();
    db.execute_one("set threads=4").unwrap();
    let error = db.execute_one(
        "create table t as select range from range(500001) union all select range from range(500000)"
    ).unwrap_err();
    assert_eq!(error, "UNION ALL row limit");
    db.execute_one("create table t(i int)").unwrap();
}

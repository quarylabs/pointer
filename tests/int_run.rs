use pointer::{Session, Value::*};

#[test]
fn drop_middle_column_commit_restart_and_rollback() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(a int,b int,c int); begin;
        insert into t select i, i-1, i+2 from range(7,-3,-2) r(i);
        alter table t drop column b; commit",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    let read = |db: &mut Session| db.execute_one("select sum(a), sum(c) from t").unwrap().rows;
    assert_eq!(read(&mut db), [vec![HugeInt(15), HugeInt(25)]]);
    db.execute(
        "begin; insert into t select i,i from generate_series(1,3) r(i);
        alter table t drop column a",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select sum(c) from t").unwrap().rows,
        [vec![HugeInt(31)]]
    );
    assert_eq!(read(&mut db.connect()), [vec![HugeInt(15), HugeInt(25)]]);
    db.execute_one("rollback").unwrap();
    assert_eq!(read(&mut db), [vec![HugeInt(15), HugeInt(25)]]);
    assert_eq!(
        db.execute_one("select * from t order by a limit 1")
            .unwrap()
            .rows,
        [vec![Int(-1), Int(1)]]
    );
}

#[test]
fn invalid_endpoint_is_atomic_and_range_limit_still_applies() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t select i from range(4) r(i)")
        .unwrap();
    assert!(
        db.execute_one("insert into t select i+1 from range(2147483646,2147483648) r(i)")
            .is_err()
    );
    assert!(
        db.execute_one("insert into t select i from range(1000001) r(i)")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select sum(i) from t").unwrap().rows,
        [vec![HugeInt(6)]]
    );
    db.execute("delete from t where i=2; insert into t values(null)")
        .unwrap();
    assert_eq!(
        db.execute_one("select count(*),sum(i) from t")
            .unwrap()
            .rows,
        [vec![BigInt(4), HugeInt(4)]]
    );
}

#[test]
fn concurrent_appends_rebase_but_schema_changes_conflict() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute(
        "create table t(i int,j int); insert into t select i,i from range(3) r(i); begin;
        insert into t select i,i from range(3,5) r(i)",
    )
    .unwrap();
    b.execute("insert into t select i,i from range(5,7) r(i)")
        .unwrap();
    a.execute_one("commit").unwrap();
    assert_eq!(
        a.execute_one("select sum(i),count(*) from t").unwrap().rows,
        [vec![HugeInt(21), BigInt(7)]]
    );
    a.execute("begin; alter table t drop column j").unwrap();
    b.execute_one("update t set j=8 where i=0").unwrap();
    assert!(a.execute_one("commit").is_err());
    assert_eq!(
        b.execute_one("select sum(j) from t").unwrap().rows,
        [vec![HugeInt(29)]]
    );
}

#[test]
fn rebase_pages_across_restart_and_keep_scan_limit() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(a int,b int);
        insert into t select i,i+1 from range(1000000) r(i);
        begin; insert into t select i,i-1 from generate_series(3,1,-1) r(i)",
    )
    .unwrap();
    db.connect()
        .execute_one("insert into t select i,i from range(2) r(i)")
        .unwrap();
    db.execute_one("commit").unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("select * from t limit 2 offset 8191")
            .unwrap()
            .rows,
        [vec![Int(8191), Int(8192)], vec![Int(8192), Int(8193)]]
    );
    assert_eq!(
        db.execute_one("select * from t limit 4 offset 999999")
            .unwrap()
            .rows,
        [
            vec![Int(999999), Int(1000000)],
            vec![Int(0), Int(0)],
            vec![Int(1), Int(1)],
            vec![Int(3), Int(2)]
        ]
    );
    assert_eq!(
        db.execute_one("select sum(y),sum(x) from t r(x,y)")
            .unwrap()
            .rows,
        [vec![HugeInt(500000500004), HugeInt(499999500007)]]
    );
    assert!(db.execute_one("select * from t").is_err());
}

#[test]
fn concurrent_runs_stay_compact_after_delete_and_refill() {
    let mut a = Session::default();
    a.execute(
        "create table t(i int); insert into t values(42); delete from t;
         insert into t select i from range(1000000) r(i);
         begin; insert into t select i from range(1, 3) r(i)",
    )
    .unwrap();
    a.connect()
        .execute_one("insert into t select i from range(3, 5) r(i)")
        .unwrap();
    a.execute_one("commit").unwrap();
    assert_eq!(
        a.execute_one("select sum(i) from t").unwrap().rows,
        [vec![HugeInt(499999500010)]]
    );
}

#[test]
fn deleted_ids_are_not_reused_by_runs() {
    let mut a = Session::default();
    a.execute("create table t(i int); insert into t select i from range(3) r(i)")
        .unwrap();
    let mut b = a.connect();
    b.execute("begin; update t set i=42 where i=1").unwrap();
    a.execute("delete from t; insert into t select i from range(3) r(i)")
        .unwrap();
    assert!(b.execute_one("commit").is_err());
    a.execute("begin; update t set i=8 where i=1").unwrap();
    b.execute_one("delete from t where i=0").unwrap();
    a.execute_one("commit").unwrap();
    assert_eq!(
        a.execute_one("select * from t order by i").unwrap().rows,
        [vec![Int(2)], vec![Int(8)]]
    );
}

#[test]
fn buffered_delete_preserves_surviving_ids_on_rebase() {
    let mut a = Session::default();
    a.execute(
        "create table t(i bigint); insert into t values (0),(1),(2);
         begin; insert into t values (3),(4),(5); delete from t where i % 2 = 0",
    )
    .unwrap();
    a.connect()
        .execute_one("update t set i=7 where i=1")
        .unwrap();
    a.execute_one("commit").unwrap();
    assert_eq!(
        a.execute_one("select i from t order by i").unwrap().rows,
        [vec![BigInt(3)], vec![BigInt(5)], vec![BigInt(7)]]
    );
}

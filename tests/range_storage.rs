use pointer::{Session, Value::*};

#[test]
fn nullable_range_copies_keep_counts_pages_and_checkpoint() {
    let mut db = Session::default().load_temporary().unwrap();
    let outputs = db.execute(
        "create table t as select case when i%2=0 then null else i end as N from range(10000000) r(i);
         create table snapshot as select * from t;
         drop table t",
    ).unwrap();
    for out in &outputs[..2] {
        assert_eq!(out.names, ["Count"]);
        assert_eq!(out.rows, [vec![BigInt(10_000_000)]]);
    }
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("select count(*), count(s.n), sum(n) from snapshot s")
            .unwrap()
            .rows,
        [vec![
            BigInt(10_000_000),
            BigInt(5_000_000),
            HugeInt(25_000_000_000_000)
        ]]
    );
    assert_eq!(
        db.execute_one("select * from snapshot limit 4 offset 9999997")
            .unwrap()
            .rows,
        [vec![BigInt(9_999_997)], vec![Null], vec![BigInt(9_999_999)]]
    );
}

#[test]
fn null_updates_preserve_copies_and_connection_snapshots() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from range(1000001) r(i);
                create table saved as select i as x from t",
    )
    .unwrap();
    let mut reader = db.connect();
    reader.execute_one("begin").unwrap();
    db.execute_one("begin").unwrap();
    assert_eq!(
        db.execute_one("update t set i=null where i%2=0")
            .unwrap()
            .rows,
        [vec![BigInt(500_001)]]
    );
    db.execute_one("commit").unwrap();
    let query = "select count(*), count(i), sum(i) from t";
    let original = [vec![
        BigInt(1_000_001),
        BigInt(1_000_001),
        HugeInt(500_000_500_000),
    ]];
    assert_eq!(reader.execute_one(query).unwrap().rows, original);
    assert_eq!(
        db.execute_one("select count(*), count(x), sum(x) from saved")
            .unwrap()
            .rows,
        original
    );
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![
            BigInt(1_000_001),
            BigInt(500_000),
            HugeInt(250_000_000_000)
        ]]
    );
    reader.execute_one("update t set i=null where i=1").unwrap();
    assert!(reader.execute_one("commit").is_err());
    assert_eq!(
        db.execute_one("update t set i=null").unwrap().rows,
        [vec![BigInt(1_000_001)]]
    );
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![BigInt(1_000_001), BigInt(0), Null]]
    );
}

#[test]
fn descending_series_and_failed_expansions() {
    let mut db = Session::default();
    db.execute_one(
        "create table t as select generate_series as i from generate_series(2000000,0,-2)",
    )
    .unwrap();
    for sql in [
        "select * from range(1000001)",
        "create table oversized as select * from range(64000001)",
        "create table bad as select missing from t",
        "select * from t",
        "select * from t order by i limit 2",
        "insert into t values (1)",
        "delete from t",
        "update t set i=null where missing=1",
        "update t set i=null where i>1 or cast('bad' as int)=1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select count(*),sum(i) from t")
            .unwrap()
            .rows,
        [vec![BigInt(1_000_001), HugeInt(1_000_001_000_000)]]
    );
    assert_eq!(
        db.execute_one("select * from t limit 2 offset 999999")
            .unwrap()
            .rows,
        [vec![BigInt(2)], vec![BigInt(0)]]
    );
}

#[test]
fn membership_masks_bind_subqueries_once() {
    let mut db = Session::default();
    db.execute_one("create table t as select case when i in (select 1) then null else i end as i from range(1000001) r(i)").unwrap();
    assert_eq!(
        db.execute_one("select count(i), sum(i) from t")
            .unwrap()
            .rows,
        [vec![BigInt(1_000_000), HugeInt(500_000_499_999)]]
    );
}

#[test]
fn metadata_edits_keep_the_range_snapshot() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from range(1000001) r(i);
                create table saved as select * from t;
                alter table t rename column i to n;
                alter table t alter column n set default 42",
    )
    .unwrap();
    for sql in ["select sum(n) from t", "select sum(i) from saved"] {
        assert_eq!(
            db.execute_one(sql).unwrap().rows,
            [vec![HugeInt(500_000_500_000)]]
        );
    }
}

#[test]
fn range_aggregates_bind_the_visible_column_name() {
    let mut db = Session::default();
    db.execute_one("create table t as select * from range(1000001) r(i)")
        .unwrap();
    assert_eq!(
        db.execute_one("select count(x), sum(a.x) from t a(x)")
            .unwrap()
            .rows,
        [vec![BigInt(1_000_001), HugeInt(500_000_500_000)]]
    );
    assert!(db.execute_one("select sum(i) from t a(x)").is_err());
    assert!(db.execute_one("select count(*) from t a(x,y)").is_err());
}

#[test]
fn checked_addition_preserves_mask_copies_and_rollback() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute_one("create table t as select * from generate_series(1000000,0,-1) r(i)")
        .unwrap();
    let shift = "update t set i=i+9223372036853775808";
    assert_eq!(db.execute_one(shift).unwrap_err(), "integer overflow");
    assert_eq!(
        db.execute_one("select * from t limit 2").unwrap().rows,
        [vec![BigInt(1_000_000)], vec![BigInt(999_999)]]
    );
    db.execute(
        "update t set i=null where i=1000000;
                create table saved as select * from t;
                begin",
    )
    .unwrap();
    let affected = [vec![BigInt(1_000_001)]];
    assert_eq!(
        db.execute_one("update t as a set i=-3+a.i").unwrap().rows,
        affected
    );
    let totals = "select count(i),sum(i) from t";
    assert_eq!(
        db.execute_one(totals).unwrap().rows,
        [vec![BigInt(1_000_000), HugeInt(499_996_500_000)]]
    );
    db.execute_one("rollback").unwrap();
    assert_eq!(
        db.execute_one(totals).unwrap().rows,
        [vec![BigInt(1_000_000), HugeInt(499_999_500_000)]]
    );
    assert_eq!(db.execute_one(shift).unwrap().rows, affected);
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("update t set i=i+1").unwrap_err(),
        "integer overflow"
    );
    assert_eq!(
        db.execute_one("select * from t limit 2").unwrap().rows,
        [vec![Null], vec![BigInt(i64::MAX)]]
    );
    assert_eq!(
        db.execute_one(totals).unwrap().rows,
        [vec![
            BigInt(1_000_000),
            HugeInt(9_223_372_036_854_275_807_500_000)
        ]]
    );
    assert_eq!(
        db.execute_one("select * from saved limit 2").unwrap().rows,
        [vec![Null], vec![BigInt(999_999)]]
    );
    db.execute_one("update t set i=null").unwrap();
    assert_eq!(db.execute_one("update t set i=i+1").unwrap().rows, affected);
    assert_eq!(
        db.execute_one(totals).unwrap().rows,
        [vec![BigInt(0), Null]]
    );
}

#[test]
fn addition_checks_the_last_value_and_rejects_nonuniform_edits() {
    let mut db = Session::default();
    db.execute_one("create table t as select * from range(1000001) r(i)")
        .unwrap();
    assert_eq!(
        db.execute_one("update t set i=i+9223372036853775808")
            .unwrap_err(),
        "integer overflow"
    );
    for sql in [
        "update t set i=i+1 where i>0",
        "update t set i=i+1 returning i",
        "update t set i=i+i",
        "update t set i=missing+1",
        "update t set i=i+1.5",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select sum(i) from t").unwrap().rows,
        [vec![HugeInt(500_000_500_000)]]
    );
}

#[test]
fn scalar_projection_pruning_and_range_counts_coexist() {
    let mut db = Session::default();
    db.execute("create table t as select * from range(1000001) r(i);
                create table small as select coalesce(1,(select 2147483647+1),i) as x from (values (2)) v(i)").unwrap();
    assert_eq!(
        db.execute_one(
            "select (select count(i) from t), exists(select max(i) from t), (select x from small)"
        )
        .unwrap()
        .rows,
        [vec![BigInt(1_000_001), Bool(true), Int(1)]]
    );
}

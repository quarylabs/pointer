use pointer::{Session, Value::*};

#[test]
fn ordinary_prefix_crosses_the_materialization_boundary() {
    let mut db = Session::default();
    db.execute_one("create table t as select * from range(500000) r(i)")
        .unwrap();
    let mut reader = db.connect();
    let append = "insert into t select * from range(500000,1000001)";
    let totals = "select count(*),sum(i) from t";
    let original = [vec![BigInt(500_000), HugeInt(124_999_750_000)]];
    let extended = [vec![BigInt(1_000_001), HugeInt(500_000_500_000)]];
    db.execute_one("begin").unwrap();
    assert_eq!(
        db.execute_one(append).unwrap().rows,
        [vec![BigInt(500_001)]]
    );
    assert_eq!(db.execute_one(totals).unwrap().rows, extended);
    assert_eq!(reader.execute_one(totals).unwrap().rows, original);
    db.execute_one("rollback").unwrap();
    assert_eq!(db.execute_one(totals).unwrap().rows, original);
    db.execute_one("begin").unwrap();
    db.execute_one(append).unwrap();
    db.execute_one("commit").unwrap();
    assert_eq!(reader.execute_one(totals).unwrap().rows, extended);
    assert_eq!(
        db.execute_one("select * from t limit 2 offset 499999")
            .unwrap()
            .rows,
        [vec![BigInt(499_999)], vec![BigInt(500_000)]]
    );
    assert!(db.execute_one("select * from t").is_err());
}

#[test]
fn promotion_checks_every_prefix_row_and_preserves_the_cap() {
    let mut db = Session::default();
    db.execute("create table t(i bigint); insert into t values (0),(8),(2)")
        .unwrap();
    assert!(
        db.execute_one("insert into t select * from range(3,1000005)")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select sum(i) from t").unwrap().rows,
        [vec![HugeInt(10)]]
    );
    db.execute("create table d as select * from range(9,5,-2) r(i)")
        .unwrap();
    assert!(
        db.execute_one("insert into d select * from range(5,-128000000,-2)")
            .is_err()
    );
    db.execute_one("insert into d select * from range(5,-1999993,-2)")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from d limit 2 offset 1")
            .unwrap()
            .rows,
        [vec![BigInt(7)], vec![BigInt(5)]]
    );
}

#[test]
fn contiguous_append_is_private_until_commit() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from range(5000000) tbl(i);
                create table saved as select * from t",
    )
    .unwrap();
    let mut reader = db.connect();
    let append = "insert into t select * from range(5000000,10000000) tbl(i)";
    let totals = "select count(*),sum(i) from t";
    let original = [vec![BigInt(5_000_000), HugeInt(12_499_997_500_000)]];
    let extended = [vec![BigInt(10_000_000), HugeInt(49_999_995_000_000)]];
    db.execute_one("begin").unwrap();
    let result = db.execute_one(append).unwrap();
    assert_eq!(result.names, ["Count"]);
    assert_eq!(result.rows, [vec![BigInt(5_000_000)]]);
    assert_eq!(db.execute_one(totals).unwrap().rows, extended);
    assert_eq!(
        db.execute_one("select * from t limit 2 offset 4999999")
            .unwrap()
            .rows,
        [vec![BigInt(4_999_999)], vec![BigInt(5_000_000)]]
    );
    assert_eq!(reader.execute_one(totals).unwrap().rows, original);
    db.execute("drop table t; rollback").unwrap();
    assert_eq!(db.execute_one(totals).unwrap().rows, original);

    reader.execute("begin; select count(*) from t").unwrap();
    db.execute_one("begin").unwrap();
    db.execute_one(append).unwrap();
    db.execute_one("commit").unwrap();
    assert_eq!(reader.execute_one(totals).unwrap().rows, original);
    reader.execute_one("commit").unwrap();
    assert_eq!(reader.execute_one(totals).unwrap().rows, extended);
    assert_eq!(
        db.execute_one("select count(*),sum(i) from saved")
            .unwrap()
            .rows,
        original
    );
}

#[test]
fn successive_descending_appends_preserve_null_mask_and_reject_stale_edits() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from generate_series(2000000,0,-2) r(i);
                update t set i=null where i=0",
    )
    .unwrap();
    let mut writer = db.connect();
    writer.execute("begin; update t set i=null").unwrap();
    db.execute(
        "begin;
                insert into t select * from generate_series(-2,-128,-2);
                insert into t select * from range(-130,-132,-2);
                commit",
    )
    .unwrap();
    assert!(writer.execute_one("commit").is_err());
    assert_eq!(
        db.execute_one("select * from t limit 2 offset 1000000")
            .unwrap()
            .rows,
        [vec![Null], vec![BigInt(-2)]]
    );
    assert_eq!(
        db.execute_one("select * from t limit 1 offset 1000065")
            .unwrap()
            .rows,
        [vec![BigInt(-130)]]
    );
    assert_eq!(
        db.execute_one("select count(*),count(i),sum(i) from t")
            .unwrap()
            .rows,
        [vec![
            BigInt(1_000_066),
            BigInt(1_000_065),
            HugeInt(1_000_000_995_710)
        ]]
    );
}

#[test]
fn append_materializes_membership_bounds() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from range(1000001) r(i);
                begin;
                insert into t select * from range(1000001,
                    case when 1 in (select 1) then 1000002 else 1000001 end)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select count(*) from t").unwrap().rows,
        [vec![BigInt(1_000_002)]]
    );
}

#[test]
fn invalid_appends_leave_bounds_intact() {
    let mut db = Session::default();
    db.execute_one("create table t as select * from range(1000001) r(i)")
        .unwrap();
    for source in [
        "range(1000000,2000002)",
        "range(1000002,2000004)",
        "range(1000001,1000010,2)",
        "range(1000001,64000001)",
        "range(1000001,2000002) where false",
        "range(1000001,2000002) limit 1",
    ] {
        assert!(
            db.execute_one(&format!("insert into t select * from {source}"))
                .is_err(),
            "{source}"
        );
    }
    assert_eq!(
        db.execute_one("insert into t select * from range(0)")
            .unwrap()
            .rows,
        [vec![BigInt(0)]]
    );
    db.execute_one("insert into t select * from range(1000001,64000000)")
        .unwrap();
    assert_eq!(
        db.execute_one("select count(*) from t").unwrap().rows,
        [vec![BigInt(64_000_000)]]
    );
    assert!(db.execute_one("select * from t").is_err());
}

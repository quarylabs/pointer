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
fn filtered_pages_count_matches_not_source_rows() {
    let mut db = Session::default();
    db.execute_one("create table t as select * from range(1,4000002,2) r(i)")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from t a(x) where a.x=3 or x>1999999 limit 3")
            .unwrap()
            .rows,
        [
            vec![BigInt(3)],
            vec![BigInt(2000001)],
            vec![BigInt(2000003)]
        ]
    );
    assert_eq!(
        db.execute_one("select * from t where i>1999999 limit 3 offset 1000000")
            .unwrap()
            .rows,
        [vec![BigInt(4000001)]]
    );
    assert!(
        db.execute_one("select * from t where missing=0 limit 0")
            .is_err()
    );
    assert!(
        db.execute_one("select * from t where i>4000001")
            .unwrap()
            .rows
            .is_empty()
    );
    assert!(
        db.execute_one("create table bad as select * from t where i>1999999")
            .is_err()
    );
    assert!(db.execute_one("select * from bad limit 1").is_err());
}

#[test]
fn selective_ctas_respects_stride_nulls_and_snapshot_isolation() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from range(17,-1000000,-1) r(i);
                update t set i=null where i=0",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("create table u as select * from t where i%10=0")
            .unwrap()
            .rows,
        [vec![BigInt(100000)]]
    );
    db.execute_one("drop table t").unwrap();
    assert_eq!(
        db.execute_one("select * from u limit 3").unwrap().rows,
        [vec![BigInt(10)], vec![BigInt(-10)], vec![BigInt(-20)]]
    );
}

#[test]
fn bound_membership_preserves_order_masks_and_exact_bigints() {
    let mut db = Session::default();
    db.execute("create table t as select * from range(9007199254740997,9007199250740997,-2) r(i);
        update t set i=null where i=9007199254740995;
        create table keys as values (9007199254740991),(9007199254740995),(9007199254740993),(9007199254740994),(9007199254740997),(9007199254740993),(NULL)").unwrap();
    assert_eq!(
        db.execute_one("select * from t where i in (select * from keys)")
            .unwrap()
            .rows,
        [
            vec![BigInt(9007199254740997)],
            vec![BigInt(9007199254740993)],
            vec![BigInt(9007199254740991)]
        ]
    );
    assert_eq!(
        db.execute_one("select * from t where i in (select * from keys) limit 1 offset 1")
            .unwrap()
            .rows,
        [vec![BigInt(9007199254740993)]]
    );
    assert_eq!(
        db.execute_one("select * from t where i not in (select 9007199254740997) limit 1")
            .unwrap()
            .rows,
        [vec![BigInt(9007199254740993)]]
    );
    assert!(
        db.execute_one("select * from t where i in (select 'bad') limit 0")
            .is_err()
    );
    assert!(
        db.execute_one("select * from t where i+9223372036854775807 in (select 1) limit 1")
            .is_err()
    );
}

#[test]
fn oversized_filtered_snapshot_keeps_order_counts_and_guards() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute_one("create table t as select * from range(10000000) r(i)")
        .unwrap();
    assert_eq!(
        db.execute_one(
            "create table u as select * from t where i%100=0 or (i>=3000000 and i<=4000000)"
        )
        .unwrap()
        .rows,
        [vec![BigInt(1_090_000)]]
    );
    db.execute("create table saved as select i as n from u; drop table u; create table u as select * from saved a(i); drop table saved").unwrap();
    assert!(
        db.execute_one("create table bad as select case when i=0 then null else i end from u")
            .is_err()
    );
    db.execute_one("drop table t").unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("select count(*),count(distinct i),sum(i) from u")
            .unwrap()
            .rows,
        [vec![
            BigInt(1_090_000),
            BigInt(1_090_000),
            HugeInt(3_964_995_000_000)
        ]]
    );
    assert_eq!(
        db.execute_one("select * from u limit 3 offset 29999")
            .unwrap()
            .rows,
        [
            vec![BigInt(2999900)],
            vec![BigInt(3000000)],
            vec![BigInt(3000001)]
        ]
    );
    assert_eq!(
        db.execute_one("select * from u where i>=4000000 limit 2 offset 1")
            .unwrap()
            .rows,
        [vec![BigInt(4000100)], vec![BigInt(4000200)]]
    );
    for sql in [
        "select * from u",
        "insert into u values (1)",
        "update u set i=null",
        "delete from u",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select * from u limit 3 offset 1029999")
            .unwrap()
            .rows,
        [
            vec![BigInt(3999999)],
            vec![BigInt(4000000)],
            vec![BigInt(4000100)]
        ]
    );
}

#[test]
fn segmented_ctas_binds_before_publish_and_rolls_back() {
    let mut db = Session::default();
    db.execute_one("create table t as select * from range(2000003,0,-1) r(i)")
        .unwrap();
    assert!(
        db.execute_one("create table u as select * from t where missing%10=0 or i>4")
            .is_err()
    );
    db.execute_one("begin").unwrap();
    db.execute_one("create table u as select * from t a(x) where (a.x<2000000 and x>9) or x%10=0")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from u limit 3").unwrap().rows,
        [
            vec![BigInt(2000000)],
            vec![BigInt(1999999)],
            vec![BigInt(1999998)]
        ]
    );
    assert_eq!(
        db.execute_one("select count(*) from u").unwrap().rows,
        [vec![BigInt(1999991)]]
    );
    db.execute("alter table u rename column x to n; alter table u alter column n set default 42")
        .unwrap();
    assert_eq!(
        db.execute_one("select count(n) from u").unwrap().rows,
        [vec![BigInt(1999991)]]
    );
    db.execute_one("rollback").unwrap();
    assert!(db.execute_one("select count(*) from u").is_err());
}

#[test]
fn segmented_ctas_uses_bigint_bounds_and_divisors() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from range(3000000000,3002000000) r(i);
        create table u as select * from t where i%3000000000=0 or i>=3000000010",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select count(*) from u").unwrap().rows,
        [vec![BigInt(1999991)]]
    );
    assert_eq!(
        db.execute_one("select * from u limit 2").unwrap().rows,
        [vec![BigInt(3000000000)], vec![BigInt(3000000010)]]
    );
}

#[test]
fn descending_sample_handles_minimum_bigint_divisor() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from range(2000000,-1,-1) r(i);
        create table u as select * from t where i%(-9223372036854775808)=0 or i>5",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from u limit 2 offset 1999994")
            .unwrap()
            .rows,
        [vec![BigInt(6)], vec![BigInt(0)]]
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

#[test]
fn rejected_range_aggregate_does_not_advance_seed() {
    let mut db = Session::default();
    db.execute("create table t as select * from range(1000001); select setseed(0.42)")
        .unwrap();
    let first = db.execute_one("select random()").unwrap().rows;
    db.execute_one("select setseed(0.42)").unwrap();
    assert_eq!(
        db.execute_one("select count(random()) from t").unwrap_err(),
        "cross product limit"
    );
    assert_eq!(db.execute_one("select random()").unwrap().rows, first);
}

#[test]
fn replacing_a_range_reads_the_old_snapshot_and_respects_cte_scope() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from range(1000001) r(i);
                create or replace table t as select i as j from t;
                create table small as with t as (select 7 as j) select * from t",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select count(j) from t").unwrap().rows,
        [[BigInt(1_000_001)]]
    );
    assert_eq!(
        db.execute_one("select j from small").unwrap().rows,
        [[Int(7)]]
    );
}

use pointer::{Session, Value::*};

fn setup() -> Session {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (1),(2),(3)")
        .unwrap();
    db
}

#[test]
fn empty_delete_does_not_conflict_with_concurrent_drop_of_compact_table() {
    let mut db = Session::default();
    db.execute(
        "create table t as select i, concat('a', i) as v from range(2) r(i);
         insert into t select i+2, concat('b', i) from t",
    )
    .unwrap();
    let mut other = db.connect();
    db.execute("begin").unwrap();
    let result = db
        .execute_one("with d as (delete from t where i > 3 returning *) select * from d")
        .unwrap();
    assert!(result.rows.is_empty());
    other.execute("drop table t").unwrap();
    db.execute("commit").unwrap();
}

#[test]
fn materializes_old_values_once_and_reads_survivors() {
    let mut db = setup();
    let mut observer = db.connect();
    let result = db
        .execute_one(
            "with d(x, y) as not materialized (delete from t where i < 3 returning t.*, i + 10)
         select a.x, b.y, t.i from d a, d b, t where a.x = b.x order by 1",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Int(1), Int(11), Int(3)], vec![Int(2), Int(12), Int(3)]]
    );
    assert_eq!(observer.execute_one("from t").unwrap().rows, [vec![Int(3)]]);
    assert!(db.execute_one("from d").is_err());
}

#[test]
fn deletes_in_order_even_if_unreferenced_or_limited() {
    let mut db = setup();
    let result = db
        .execute_one(
            "with keys(k) as (values (1)),
              first_del as (delete from t where i in (select k from keys) returning i),
              second_del as (delete from t where i <= 2 returning i as removed)
         select removed from second_del",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(2)]]);
    db.execute_one("with d as (delete from t returning *) select * from d limit 0")
        .unwrap();
    assert!(db.execute_one("from t").unwrap().rows.is_empty());
}

#[test]
fn count_without_returning_and_typed_empty_returning() {
    let mut db = setup();
    let count = db
        .execute_one("with d as (delete from t) select count from d")
        .unwrap();
    assert_eq!(count.rows, [vec![BigInt(3)]]);
    let empty = db
        .execute_one("with d as (delete from t returning i) select count(*), sum(i) from d")
        .unwrap();
    assert_eq!(empty.rows, [vec![BigInt(0), Null]]);
}

#[test]
fn failures_do_not_publish_any_delete() {
    let mut db = setup();
    for sql in [
        "with d as (delete from t returning i) select missing from d",
        "with d as (delete from t returning i) select i + 2147483646 from d",
        "with d as (delete from t returning i + 2147483646) select 1",
        "with d as (delete from t where i=1), e as (delete from t returning missing) select 1",
        "with d(x,y) as (delete from t returning i) select * from d",
        "with recursive d as (delete from t returning i) select * from d",
        "select * from (with d as (delete from t returning i) select * from d) x",
        "with t as (select 1 as i), d as (delete from t returning i) select * from d",
        "with d as (delete from t returning i in (select 1)) select * from d",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
        assert_eq!(
            db.execute_one("from t order by i").unwrap().rows,
            [vec![Int(1)], vec![Int(2)], vec![Int(3)]],
            "{sql}"
        );
    }
}

#[test]
fn pending_append_returns_both_slices_and_respects_transactions() {
    let mut db = setup();
    let mut observer = db.connect();
    for end in ["rollback", "commit"] {
        db.execute("begin; insert into t values (4),(5)").unwrap();
        let result = db
            .execute_one(
                "with deleted as (delete from t where i % 2 = 0 returning i)
             select count(*), sum(i) from deleted",
            )
            .unwrap();
        assert_eq!(result.rows, [vec![BigInt(2), HugeInt(6)]]);
        assert_eq!(
            observer.execute_one("from t order by i").unwrap().rows,
            [vec![Int(1)], vec![Int(2)], vec![Int(3)]]
        );
        db.execute_one(end).unwrap();
    }
    assert_eq!(
        observer.execute_one("from t order by i").unwrap().rows,
        [vec![Int(1)], vec![Int(3)], vec![Int(5)]]
    );
}

#[test]
fn pending_target_reads_flush_and_failed_outer_query_rolls_back() {
    let mut db = setup();
    db.execute("begin; insert into t values (4)").unwrap();
    let result = db
        .execute_one("with d as (delete from t where i<4 returning i) select i from t")
        .unwrap();
    assert_eq!(result.rows, [vec![Int(4)]]);
    db.execute("rollback; begin; insert into t values (4)")
        .unwrap();
    assert!(
        db.execute_one("with d as (delete from t returning i) select missing from d")
            .is_err()
    );
    db.execute_one("rollback").unwrap();
    assert_eq!(
        db.execute_one("from t order by i").unwrap().rows,
        [vec![Int(1)], vec![Int(2)], vec![Int(3)]]
    );
}

use pointer::{Session, Value::*};

#[test]
fn duplicate_keys_match_each_target_once_and_skip_nulls() {
    let mut db = Session::default();
    let results = db
        .execute(
            "create table t(i int);
         insert into t values (1),(1),(2),(null);
         delete from t as dst using (values (1),(1),(null)) s(k)
           where s.k=dst.i returning dst.i;
         select * from t order by i;
         delete from t using range(0);
         delete from t using t",
        )
        .unwrap();
    assert_eq!(results[2].rows, [vec![Int(1)], vec![Int(1)]]);
    assert_eq!(results[3].rows, [vec![Int(2)], vec![Null]]);
    assert_eq!(results[4].rows, [vec![BigInt(0)]]);
    assert_eq!(results[5].rows, [vec![BigInt(2)]]);
}

#[test]
fn joined_self_scan_sees_buffered_rows_and_rolls_back() {
    let mut db = Session::default();
    let results = db
        .execute(
            "create table t(i int);
         insert into t values (1),(2);
         begin;
         insert into t values (3);
         delete from t dst using t src join (values (3),(3)) d(k) on src.i=d.k,
           range(2) r where dst.i<src.i;
         select * from t;
         rollback;
         select * from t order by i",
        )
        .unwrap();
    assert_eq!(results[4].rows, [vec![BigInt(2)]]);
    assert_eq!(results[5].rows, [vec![Int(3)]]);
    assert_eq!(results[7].rows, [vec![Int(1)], vec![Int(2)]]);
}

#[test]
fn large_integer_join_releases_deleted_keys_for_reinsert() {
    let mut db = Session::default();
    let results = db
        .execute(
            "create table t(i int primary key);
         begin;
         insert into t select range from range(5000);
         delete from t using (select range from range(5000) union all select 4999) d(x)
           where t.i=d.x;
         insert into t select range from range(5000);
         commit;
         select count(*), count(distinct i) from t",
        )
        .unwrap();
    assert_eq!(results[3].rows, [vec![BigInt(5000)]]);
    assert_eq!(results[6].rows, [vec![BigInt(5000), BigInt(5000)]]);
}

#[test]
fn binding_predicate_and_projection_errors_leave_target_unchanged() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (1),(2)")
        .unwrap();
    for sql in [
        "delete from t using t where t.i=1",
        "delete from t using t s where i=1",
        "delete from t using range(0) where missing=1",
        "delete from t using range(1) s returning s.range",
        "delete from t using (values ('1'),('bad')) d(k) where i=cast(k as int)",
        "delete from t using range(1) returning cast(if(i=1,'1','bad') as int)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select * from t order by i").unwrap().rows,
        [vec![Int(1)], vec![Int(2)]]
    );
}

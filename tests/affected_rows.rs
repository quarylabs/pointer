use pointer::{Output, Session, Value::*};

fn assert_count(out: &Output, expected: i64) {
    assert_eq!(out.names, ["Count"]);
    assert_eq!(out.rows, [vec![BigInt(expected)]]);
}

#[test]
fn counts_in_batch_order_and_includes_unchanged_matches() {
    let mut db = Session::default();
    let results = db
        .execute(
            "create table t(i int);
             insert into t values (1),(1),(2),(null);
             insert into t select i from t where i=2;
             update t set i=i where i=1;
             update t set i=2;
             delete from t where i=2",
        )
        .unwrap();
    assert_eq!(results.len(), 6);
    assert!(results[0].rows.is_empty());
    for (out, n) in results[1..].iter().zip([4, 1, 2, 5, 5]) {
        assert_count(out, n);
    }
}

#[test]
fn zero_matches_return_zero_unless_returning_is_explicit() {
    let mut db = Session::default();
    db.execute("create table t(i int)").unwrap();
    for sql in [
        "insert into t select i from t",
        "update t set i=1",
        "delete from t",
    ] {
        assert_count(&db.execute_one(sql).unwrap(), 0);
        let out = db.execute_one(&format!("{sql} returning i")).unwrap();
        assert_eq!(out.names, ["i"]);
        assert!(out.rows.is_empty());
    }
}

#[test]
fn counts_are_statement_local_even_when_rolled_back() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (1)")
        .unwrap();
    for sql in ["update t set i=1", "delete from t"] {
        db.execute("begin").unwrap();
        assert_count(&db.execute_one("insert into t values (2)").unwrap(), 1);
        assert_count(&db.execute_one(sql).unwrap(), 2);
        db.execute("rollback").unwrap();
        assert_eq!(
            db.execute_one("select * from t").unwrap().rows,
            [vec![Int(1)]]
        );
    }
}

#[test]
fn errors_do_not_publish_partial_changes_or_counts() {
    let mut db = Session::default();
    db.execute("create table t(i int, s varchar); insert into t values (1,'3'),(2,'bad')")
        .unwrap();
    let before = db.execute_one("select * from t").unwrap();
    for sql in [
        "insert into t values (3,'4'),('bad','5')",
        "update t set i=cast(s as int)",
        "delete from t where cast(s as int)=3",
        "delete from t; select 1",
    ] {
        assert!(db.execute_one(sql).is_err());
        assert_eq!(db.execute_one("select * from t").unwrap().rows, before.rows);
    }
}

#[test]
fn update_from_counts_matches_before_collapsing_duplicate_targets() {
    let mut db = Session::default();
    db.execute("create table t(i int primary key, v int); insert into t values (1,0),(2,0)")
        .unwrap();
    let sql = "update t set v=s.n from (values (1,3),(1,4),(2,5)) s(k,n) where t.i=s.k";
    assert_count(&db.execute_one(sql).unwrap(), 3);
    assert_count(
        &db.execute_one("update t set v=1 from (values (9)) s(k) where t.i=s.k")
            .unwrap(),
        0,
    );
    assert_eq!(
        db.execute_one("select v from t order by v").unwrap().rows,
        [vec![Int(4)], vec![Int(5)]]
    );
}

use pointer::{Output, Session, Value::*};

fn assert_count(out: &Output, expected: i64) {
    assert_eq!(out.names, ["Count"]);
    assert_eq!(out.rows, [vec![BigInt(expected)]]);
}

#[test]
fn ctas_counts_materialized_rows_including_empty_results() {
    let mut db = Session::default();
    let results = db
        .execute(
            "create table src(i int);
             insert into src values (1),(2),(2),(3);
             create table if not exists t as select i from src where i>1 order by i limit 2;
             create table e as select i from t where i=0;
             select * from t;
             select * from e",
        )
        .unwrap();
    assert!(results[0].rows.is_empty());
    assert_count(&results[1], 4);
    assert_count(&results[2], 2);
    assert_count(&results[3], 0);
    assert_eq!(results[4].rows, [vec![Int(2)], vec![Int(2)]]);
    assert_eq!(results[5].names, ["i"]);
    assert!(results[5].rows.is_empty());
}

#[test]
fn skipped_ctas_binds_without_execution_or_count_row() {
    let mut db = Session::default();
    db.execute("create table t as select 7 as i").unwrap();
    for source in [
        "select i from t",
        "select * from t order by i limit 1",
        "select i from t order by i limit 1 offset 1",
        "select a.name from (show tables) a join (show tables) b on cast(a.name as int)=1",
        "select a.column_name from (describe t) a join (describe t) b on cast(a.column_name as int)=1",
        "select cast('bad' as int)",
        "select * from (values (1//0)) v(x)",
        "select * from range(1000001)",
        "select generate_series from generate_series(1000001)",
        "select j.i from t j where j.i=7",
    ] {
        let out = db
            .execute_one(&format!("create table if not exists T as {source}"))
            .unwrap();
        assert_eq!(out.names, ["Count"]);
        assert!(out.rows.is_empty());
    }
    for source in [
        "select * from absent",
        "select missing from t",
        "select * from (describe absent)",
        "select missing from (show tables)",
    ] {
        assert!(
            db.execute_one(&format!("create table if not exists t as {source}"))
                .is_err()
        );
    }
    assert!(db.execute_one("create table t as select 8").is_err());
    assert_eq!(
        db.execute_one("select i from t").unwrap().rows,
        [vec![Int(7)]]
    );
}

#[test]
fn failed_or_rolled_back_ctas_leaves_no_table() {
    let mut db = Session::default();
    assert!(
        db.execute_one(
            "create table if not exists t as select cast(s as int) from (values ('1'),('bad')) v(s)"
        )
        .is_err()
    );
    assert!(db.execute_one("select * from t").is_err());
    db.execute("begin").unwrap();
    assert_count(&db.execute_one("create table t as select 1").unwrap(), 1);
    db.execute("rollback").unwrap();
    assert!(db.execute_one("select * from t").is_err());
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

#[test]
fn ctas_respects_star_scan_modifiers() {
    let mut db = Session::default();
    db.execute("create table src as select * from range(4)")
        .unwrap();
    for (name, clause, expected) in [
        ("ordered", "order by range desc", vec![3, 2, 1, 0]),
        ("limited", "limit 2", vec![0, 1]),
        ("skipped", "offset 3", vec![3]),
    ] {
        let output = db
            .execute_one(&format!(
                "create table {name} as select * from src {clause}"
            ))
            .unwrap();
        assert_count(&output, expected.len() as i64);
        let rows = db
            .execute_one(&format!("select * from {name}"))
            .unwrap()
            .rows;
        assert_eq!(
            rows,
            expected
                .into_iter()
                .map(|i| vec![BigInt(i)])
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn direct_ctas_rejects_duplicate_folded_names() {
    let mut db = Session::default();
    db.execute_one("create table src as select row_number() over () as A, 1 as a")
        .unwrap();
    assert_eq!(
        db.execute_one("create table dst as select * from src")
            .unwrap_err(),
        "duplicate column a"
    );
}

use pointer::Session;

#[test]
fn trailing_commas_end_values_fields_and_rows() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (2,), (1), /* end */;")
        .unwrap();
    for (sql, expected) in [
        ("select * from t order by i", "values (1), (2)"),
        ("values (1, 2,), (3, 4,),", "values (1, 2), (3, 4)"),
        ("values (2), (1), order by 1 limit 1", "values (1)"),
        ("values (1), union all values (2),", "values (1), (2)"),
        ("select * from (values (1),) v", "values (1)"),
        ("select v.i from values (1), as v(i)", "values (1)"),
        (
            "select * from values (1) v, range(1)",
            "values (1, 0::bigint)",
        ),
        (
            "select * from values (1),, range(1)",
            "values (1, 0::bigint)",
        ),
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap().rows,
            db.execute_one(expected).unwrap().rows,
            "{sql}"
        );
    }
}

#[test]
fn values_still_requires_complete_fields_and_rows() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    for sql in [
        "values ,",
        "values ()",
        "values (,1)",
        "values (1,,)",
        "values (1,,2)",
        "values (1),,",
        "values (1),, (2)",
        "values (1), garbage",
        "select * from values (1), range(2)",
        "insert into t values (1), ()",
        "insert into t values (1), (2, 3,)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
}

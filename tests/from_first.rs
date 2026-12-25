use pointer::Session;

#[test]
fn from_first_matches_select_first() {
    let mut db = Session::default();
    db.execute_one("create table t as select x, x + 1 as y from range(4) r(x)")
        .unwrap();
    for (from, select) in [
        (
            "from t where x > 0 order by y desc limit 2",
            "select * from t where x > 0 order by y desc limit 2",
        ),
        (
            "from t join range(3) r(i) on x = i select y + i as n where i > 0 order by n",
            "select y + i as n from t join range(3) r(i) on x = i where i > 0 order by n",
        ),
        (
            "from t, range(2) r(i) select i, sum(y) group by i order by i",
            "select i, sum(y) from t, range(2) r(i) group by i order by i",
        ),
        (
            r#"from (from t select x as "select") d union all from t select y order by 1"#,
            r#"select "select" from (select x as "select" from t) d union all select y from t order by 1"#,
        ),
    ] {
        let actual = db.execute_one(from).unwrap();
        let expected = db.execute_one(select).unwrap();
        assert_eq!(actual.names, expected.names, "{from}");
        assert_eq!(actual.rows, expected.rows, "{from}");
    }
}

#[test]
fn from_first_requires_one_source_list_and_a_complete_projection() {
    let mut db = Session::default();
    for sql in [
        "from",
        "from range(1) select",
        "from range(1) select * from range(2)",
        "from range(1) where true select *",
        "from range(1) select missing",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

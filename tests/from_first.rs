use pointer::{
    Session,
    Value::{Bool, Int},
};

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

#[test]
fn replay_quoted_series_and_grouped_joins() {
    let mut db = Session::default();
    db.execute("create table u(i int); insert into u values (6); create table t(i int)")
        .unwrap();
    for source in [
        r#"SELECT 1 FROM "range"(1)"#,
        r#"SELECT i FROM ("range"(1) CROSS JOIN (SELECT i FROM u) AS d)"#,
    ] {
        for suffix in ["", " returning i"] {
            let insert = format!("insert into t(i) {source}{suffix}");
            let direct = db.execute_one(&insert).unwrap();
            db.execute_one(&format!("prepare p as {insert}")).unwrap();
            assert_eq!(db.execute_one("execute p").unwrap().rows, direct.rows);
        }
    }
    assert_eq!(
        db.execute_one("select distinct i from t order by i")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(6)]]
    );
}

#[test]
fn series_names_and_left_groups_preserve_source_semantics() {
    let mut db = Session::default();
    db.execute("create table u(i int); insert into u values (6)")
        .unwrap();
    for (source, plain) in [
        (r#""RaNgE"(3) r(x)"#, "range(3) r(x)"),
        (
            r#""generate_series"(1, 3) g(x)"#,
            "generate_series(1, 3) g(x)",
        ),
        (
            "(u cross join range(2) r(x)) left join range(1) s(y) on x=y",
            "u cross join range(2) r(x) left join range(1) s(y) on x=y",
        ),
    ] {
        let a = db
            .execute_one(&format!("from {source} order by all"))
            .unwrap();
        let b = db
            .execute_one(&format!("from {plain} order by all"))
            .unwrap();
        assert_eq!(a.names, b.names);
        assert_eq!(a.rows, b.rows);
    }
    db.execute_one(r#"create table "range"(i int)"#).unwrap();
    db.execute_one(r#"select i from "range""#).unwrap();
    db.execute_one("select i from range").unwrap();
}

#[test]
fn membership_distinguishes_join_groups_from_grouped_queries() {
    let mut db = Session::default();
    for (source, expected) in [
        (r#"((select 1 x) d cross join "range"(1) r)"#, true),
        ("((select 1 x) d cross join range(0) r)", false),
        (
            "((range(2) a(x) cross join range(1) b) cross join range(1) c)",
            true,
        ),
        (
            "((select 2 x) union all select 1 order by x limit 1) q",
            true,
        ),
        (
            "(((select 1 x) union all select 2) q cross join range(1) r)",
            true,
        ),
    ] {
        let sql = format!("select 1 in (select x from {source})");
        let rows = [vec![Bool(expected)]];
        assert_eq!(db.execute_one(&sql).unwrap().rows, rows, "{source}");
        db.execute_one(&format!("prepare p as {sql}")).unwrap();
        assert_eq!(db.execute_one("execute p").unwrap().rows, rows, "{source}");
    }
    db.execute_one("prepare p as select 7").unwrap();
    for source in ["((select 1 x) d)", "((select 1 x) d cross join )"] {
        let sql = format!("select 1 in (select x from {source})");
        assert!(db.execute_one(&sql).is_err());
        assert!(db.execute_one(&format!("prepare p as {sql}")).is_err());
        assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(7)]]);
    }
}

#[test]
fn invalid_sources_do_not_replace_a_prepared_statement() {
    let mut db = Session::default();
    db.execute_one("create table u(i int)").unwrap();
    db.execute_one("prepare p as select 7").unwrap();
    for sql in [
        r#"from ("range"(1))"#,
        "from (u cross join range(1)",
        "from (u cross join )",
        r#"from "range"()"#,
        r#"from "ran ge"(1)"#,
        "from ((u cross join range(1)))",
        "from u cross join (range(1) cross join )",
        "from (u cross join range(1)) as g(x,)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
        assert!(
            db.execute_one(&format!("prepare p as select * {sql}"))
                .is_err(),
            "{sql}"
        );
        assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(7)]]);
    }
}

#[test]
fn left_groups_share_the_query_depth_limit() {
    let mut db = Session::default();
    let mut source = "range(1) a".to_string();
    for i in 0..24 {
        source = format!("({source} cross join range(1) r{i})");
    }
    db.execute_one(&format!("from {source}")).unwrap();
    for sql in [
        format!("from ({source} cross join range(1) b)"),
        format!("from (select * from {source}) d"),
    ] {
        assert_eq!(db.execute_one(&sql).unwrap_err(), "query depth limit");
    }
}

#[test]
fn right_groups_finish_before_outer_padding_and_keep_qualified_slots() {
    use pointer::Value::Null;
    let mut db = Session::default();
    let sql = "select * from (values(1)) a(i) left join
        ((values(1)) b(j) join (values(2)) c(k) on j=k) on i=j";
    assert_eq!(
        db.execute_one(sql).unwrap().rows,
        [vec![Int(1), Null, Null]]
    );
    let sql = "select i,a.i,b.i,c.i from (values(1),(2)) a(i) full join
        ((values(2),(3)) b(i) full join (values(3),(4)) c(i) using(i))
        using(i) order by 1";
    let expected = [
        vec![Int(1), Int(1), Null, Null],
        vec![Int(2), Int(2), Int(2), Null],
        vec![Int(3), Null, Int(3), Int(3)],
        vec![Int(4), Null, Null, Int(4)],
    ];
    assert_eq!(db.execute_one(sql).unwrap().rows, expected);
    db.execute_one(&format!("prepare p as {sql}")).unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, expected);
}

#[test]
fn group_aliases_expose_only_the_visible_projection() {
    let mut db = Session::default();
    for (sql, row) in [
        (
            "select g.* from ((values(1)) a(i) full join (values(2)) b(i) using(i)) as g where g.i=2",
            vec![Int(2)],
        ),
        (
            "select g.i,g.i_1 from ((values(1)) a(i) cross join (values(2)) b(i)) g",
            vec![Int(1), Int(2)],
        ),
        (
            "select g.x,g.y from (values(1)) a(i) join ((values(1)) b(i) cross join (values(2)) c(i)) g(x,y) on a.i=g.x",
            vec![Int(1), Int(2)],
        ),
        (
            "select 1 in (select x from range(1) a cross join ((select 1 x) b cross join range(1) c))",
            vec![Bool(true)],
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [row], "{sql}");
    }
    db.execute_one("create table t(i int)").unwrap();
    for sql in [
        "from (t cross join range(1)) as g(x,y,z)",
        "select a.i from ((values(1)) a(i) cross join (values(2)) b(i)) g",
        "select c.* from (values(1)) a(i) cross join ((values(1)) b(i) semi join (values(1)) c(i) using(i))",
        "select a.* from (values(1)) a(i) cross join ((values(1)) a(i) cross join (values(2)) c(i))",
        "update t set i=1 from range(1) a cross join (range(1) t cross join range(1) b)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn update_target_is_not_shadowed_by_hidden_group_inputs() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (1)")
        .unwrap();
    for (kind, size) in [("semi", 1), ("anti", 0)] {
        db.execute_one(&format!(
            "update t set i=t.i+1 from range(1) d cross join
             (range(1) b {kind} join range({size}) t using(range))"
        ))
        .unwrap();
    }
    assert_eq!(db.execute_one("from t").unwrap().rows, [vec![Int(3)]]);
}

#[test]
fn right_groups_share_the_query_depth_limit() {
    let mut db = Session::default();
    let mut source = "range(1) a".to_string();
    for i in 0..24 {
        source = format!("(range(1) r{i} cross join {source})");
    }
    db.execute_one(&format!("from {source}")).unwrap();
    assert_eq!(
        db.execute_one(&format!("from (range(1) b cross join {source})"))
            .unwrap_err(),
        "query depth limit"
    );
}

#[test]
fn nested_join_groups_retain_cte_dependencies() {
    let mut db = Session::default();
    let sql = "with b as (select 1 i), c as (select 2 i)
        select g.i from (select 2 i) a join
        (b full join c using(i)) g on a.i=g.i";
    assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Int(2)]]);
}

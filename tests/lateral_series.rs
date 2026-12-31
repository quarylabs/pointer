use pointer::{Session, Value::*};

#[test]
fn global_aggregates_stream_lateral_products() {
    let mut db = Session::default();
    let count = db
        .execute_one("SELECT count(*) FROM range(2) t(i), LATERAL range(500000+i) r(x)")
        .unwrap();
    assert_eq!(count.rows, [vec![BigInt(1_000_001)]]);

    let filtered = db
        .execute_one(
            "SELECT count(*), sum(x), max(i) FROM range(2) t(i)
         CROSS JOIN generate_series(500000+i, 1, -1) r(x) WHERE x > 499999+i",
        )
        .unwrap();
    assert_eq!(
        filtered.rows,
        [vec![BigInt(2), HugeInt(1_000_001), BigInt(1)]]
    );

    let empty = db
        .execute_one("SELECT count(*), sum(x) FROM (VALUES (0), (NULL)) t(i), range(i) r(x)")
        .unwrap();
    assert_eq!(empty.rows, [vec![BigInt(0), Null]]);
}

#[test]
fn exists_prunes_aggregate_arguments_but_keeps_stream_bounds_and_filters() {
    let mut db = Session::default();
    let out = db.execute_one(
        "select exists(select sum(cast('bad' as int)) from range(2) t(i), range(i) r(x) where x=0)",
    ).unwrap();
    assert_eq!(out.rows, [vec![Bool(true)]]);
    assert_eq!(
        db.execute_one("select exists(select count(*) from range(2) t(i), range(0,3,i) r(x))")
            .unwrap_err(),
        "zero range step"
    );
}

#[test]
fn streaming_preserves_range_and_materialization_limits() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("SELECT count(*) FROM range(1) t(i), range(1000001+i) r(x) WHERE false",)
            .unwrap_err(),
        "range limit"
    );
    for projection in ["x", "count(distinct x)"] {
        let sql = format!("SELECT {projection} FROM range(2) t(i), range(500000+i) r(x) LIMIT 1");
        assert_eq!(db.execute_one(&sql).unwrap_err(), "cross product limit");
    }
}

#[test]
fn comma_series_binds_previous_columns() {
    let out = Session::default()
        .execute_one("SELECT * FROM (SELECT 1 UNION ALL SELECT 0 UNION ALL SELECT 2) AS _(x), generate_series(1, x) AS __(y) ORDER BY x, y")
        .unwrap();
    assert_eq!(out.names, ["x", "y"]);
    assert_eq!(
        out.rows,
        [
            vec![Int(1), BigInt(1)],
            vec![Int(2), BigInt(1)],
            vec![Int(2), BigInt(2)],
        ]
    );
}

#[test]
fn chained_series_bind_expressions_and_preserve_duplicates() {
    let out = Session::default()
        .execute_one(
            "select t.x, r.*, generate_series from (values (2,-2),(2,-2),(null,-1)) t(x,s)
         cross join lateral range(t.x+1,0,s) r(y), generate_series(2,y) order by all",
        )
        .unwrap();
    assert_eq!(out.names, ["x", "y", "generate_series"]);
    assert_eq!(
        out.rows,
        [
            vec![Int(2), BigInt(3), BigInt(2)],
            vec![Int(2), BigInt(3), BigInt(2)],
            vec![Int(2), BigInt(3), BigInt(3)],
            vec![Int(2), BigInt(3), BigInt(3)],
        ]
    );
}

#[test]
fn left_lateral_pads_empty_null_and_filtered_inputs() {
    let out = Session::default()
        .execute_one(
            "select * from (values (0),(1),(2),(null)) t(n)
            left join range(n) r(i) on i=1 order by n",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(0), Null],
            vec![Int(1), Null],
            vec![Int(2), BigInt(1)],
            vec![Null, Null]
        ]
    );
}

#[test]
fn inner_join_filters_generated_rows() {
    let out = Session::default()
        .execute_one(
            "select t.x, s.y from range(3) t(x) join generate_series(x,4) s(y) on y=x+2 order by x",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![BigInt(0), BigInt(2)],
            vec![BigInt(1), BigInt(3)],
            vec![BigInt(2), BigInt(4)],
        ]
    );
}

#[test]
fn only_the_first_series_alias_binds_even_on_empty_inputs() {
    let mut db = Session::default();
    for n in [0, 2] {
        for call in ["range", "generate_series"] {
            for source in [
                format!("{call}(1, {n}) s"),
                format!("range({n}) t(i), {call}(i) s"),
            ] {
                let out = db
                    .execute_one(&format!("select s.* from {source}(x,X,y)"))
                    .unwrap();
                assert_eq!(out.names, ["x"]);
                assert_eq!(out.rows.is_empty(), n == 0);
                assert!(
                    db.execute_one(&format!("select s.y from {source}(x,y)"))
                        .is_err()
                );
            }
        }
    }
    assert!(db.execute_one("from (values (1)) t(x,y)").is_err());
}

#[test]
fn lateral_binding_and_limits_apply_before_filtering() {
    for sql in [
        "from range(0) r(i), range(missing)",
        "from range(0) r(i), range(i, 'x')",
        "from range(2) a(i), range(2) b(i), range(i)",
        "from range(2) a(i) right join range(i) on true",
        "from range(2) a(i) full join range(i) on true",
        "from range(2) a(i) semi join range(i) on true",
        "from range(2) a(i), generate_series(1,3,i)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
    for (sql, reason) in [
        (
            "from range(1) a(i), generate_series(i,1000000) limit 1",
            "range limit",
        ),
        (
            "from range(2) a(i) join range(i,i+500001) on false limit 1",
            "cross product limit",
        ),
    ] {
        assert_eq!(Session::default().execute_one(sql).unwrap_err(), reason);
    }
}

#[test]
fn lateral_remains_a_table_name_outside_series_calls() {
    let mut db = Session::default();
    db.execute_one("create table lateral as select 1 as n")
        .unwrap();
    let out = db.execute_one("from lateral, lateral range(n)").unwrap();
    assert_eq!(out.rows, [vec![Int(1), BigInt(0)]]);
}

#[test]
fn mixed_joins_bind_local_and_earlier_comma_inputs() {
    let out = Session::default()
        .execute_one(
            "from range(2) a(n), range(1) b(x) join lateral range(2) r(i) on r.i=a.n order by all",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![BigInt(0), BigInt(0), BigInt(0)],
            vec![BigInt(1), BigInt(0), BigInt(1)]
        ]
    );
    let mut db = Session::default();
    let rows = db
        .execute_one("from range(2) a(n), range(1) b(x) cross join lateral range(a.n+b.x) r(i)")
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![BigInt(1), BigInt(0), BigInt(0)]]);
    let rows = db
        .execute_one("from range(2) a(n), range(1) b(x) join generate_series(b.x) r(i) on r.i=a.n")
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![BigInt(0), BigInt(0), BigInt(0)]]);
    let rows = db
        .execute_one("from range(2) a(n), range(1) b(x) left join range(n) r(i) on i=x order by n")
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![BigInt(0), BigInt(0), Null],
            vec![BigInt(1), BigInt(0), BigInt(0)]
        ]
    );
}

#[test]
fn correlated_comma_series_can_start_an_inner_or_left_chain() {
    let mut db = Session::default();
    let rows = db
        .execute_one("from range(2) a(n), range(a.n) b(x) join range(2) c(i) on c.i=b.x")
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![BigInt(1), BigInt(0), BigInt(0)]]);
    let rows = db.execute_one(
        "from range(2) a(n), generate_series(a.n) b(x) left join range(1) c(i) on x=i order by all"
    ).unwrap().rows;
    assert_eq!(
        rows,
        [
            vec![BigInt(0), BigInt(0), BigInt(0)],
            vec![BigInt(1), BigInt(0), BigInt(0)],
            vec![BigInt(1), BigInt(1), Null]
        ]
    );
}

#[test]
fn mixed_join_scope_does_not_leak_into_using_or_projection() {
    let mut db = Session::default();
    let rows = db
        .execute_one("from range(2) a(n), range(a.n) b(n) join range(2) c(n) using(n)")
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![BigInt(1), BigInt(0)]]);
    let rows = db
        .execute_one("from range(2) a(n), range(a.n) b(x) left join range(2) c(n) on n=0")
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![BigInt(1), BigInt(0), BigInt(0)]]);
    for sql in [
        "from range(0) a(n), range(a.n) b(x) join range(2) c(n) using(n)",
        "select n from range(2) a(n), range(a.n) b(n) join range(2) c(n) using(n)",
        "from range(2) a(n), range(1) b(x) cross join range(missing) r(i)",
        "from range(2) a(n), range(a.n) b(x) full join range(1) c(i) on true",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn mixed_joins_keep_product_limit_and_defer_independent_products() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select count(*) from range(1001) a(n), range(1000) b(n) cross join range(n-n) r(i)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(0)]]);
    assert_eq!(
        db.execute_one("from range(1001) a(n), range(1000) b(x) join range(a.n) r(i) on false")
            .unwrap_err(),
        "cross product limit"
    );
}

#[test]
fn narrow_lateral_bounds_and_steps_generate_bigints() {
    let out = Session::default()
        .execute_one(
            "select r.x, g.y from (values (1::tinyint, 5::smallint, 2::tinyint)) t(a,b,s),
            range(a,b,s) r(x), generate_series(b,r.x,-s) g(y) order by all",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![BigInt(1), BigInt(1)],
            vec![BigInt(1), BigInt(3)],
            vec![BigInt(1), BigInt(5)],
            vec![BigInt(3), BigInt(3)],
            vec![BigInt(3), BigInt(5)],
        ]
    );
}

#[test]
fn scalar_subqueries_do_not_make_series_joins_lateral() {
    let mut db = Session::default();
    for join in ["right", "full", "semi", "anti"] {
        for (prefix, bound, offset) in [
            ("", "(select 2)", "0"),
            ("range(1) t(k),", "2", "(select 0)"),
        ] {
            let query = |bound: &str, offset: &str| {
                format!(
                    "from {prefix} range(1) a(n) {join} join range({bound}) r(i) on n=i+{offset} order by all"
                )
            };
            let expected = db.execute_one(&query("2", "0")).unwrap();
            assert_eq!(
                db.execute_one(&query(bound, offset)).unwrap().rows,
                expected.rows
            );
        }
    }
}

#[test]
fn earlier_range_bounds_can_seed_later_bounds() {
    let mut db = Session::default();
    db.execute_one("select setseed(0)").unwrap();
    let out = db.execute_one(
        "from range(coalesce(setseed(0.42), 0), case when random()<0.5 then 1 else 2 end) order by all",
    ).unwrap();
    assert_eq!(out.rows, [vec![BigInt(0)], vec![BigInt(1)]]);
}

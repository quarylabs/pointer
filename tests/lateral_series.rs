use pointer::{Session, Value::*};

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
            "select t.x, r.y, generate_series from (values (2,-2),(2,-2),(null,-1)) t(x,s)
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
            "from range(2) a(i), range(i) r(x,y)",
            "too many column aliases",
        ),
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
fn timestamp_table_calls_shift_calendar_bounds() {
    for (sql, expected) in [
        (
            "select * from range(date '2024-01-31', timestamp '2024-04-29', interval '1 month') order by 1",
            vec![
                "2024-01-31 00:00:00",
                "2024-02-29 00:00:00",
                "2024-03-29 00:00:00",
            ],
        ),
        (
            "select * from generate_series(date '2024-03-31', date '2024-01-29', -interval '1 month') order by 1",
            vec![
                "2024-01-29 00:00:00",
                "2024-02-29 00:00:00",
                "2024-03-31 00:00:00",
            ],
        ),
        (
            "select * from generate_series(timestamp '2024-01-01', '2024-01-01 00:00:00.000003', interval '2 microseconds') order by 1",
            vec!["2024-01-01 00:00:00", "2024-01-01 00:00:00.000002"],
        ),
        (
            "from range(NULL, date '2024-01-01', interval 0 day)",
            vec![],
        ),
        (
            "from generate_series(date '2024-01-01', date '2024-01-01', NULL)",
            vec![],
        ),
        (
            "from range(date '2024-01-01', date '2024-01-02', -interval 1 day)",
            vec![],
        ),
    ] {
        let out = Session::default().execute_one(sql).unwrap();
        assert_eq!(
            out.rows
                .iter()
                .map(|r| r[0].to_string())
                .collect::<Vec<_>>(),
            expected,
            "{sql}"
        );
    }
}

#[test]
fn timestamp_range_restarts_for_each_input_across_chunks() {
    let mut db = Session::default();
    db.execute_one("SET threads = 4").unwrap();
    db.execute_one("CREATE TABLE t AS SELECT i AS val1 FROM range(1, 6001) t(i)")
        .unwrap();
    let out = db
        .execute_one(
            "SELECT count(*), count(DISTINCT x), max(x) FROM t,
         LATERAL range(TIMESTAMP '2020-01-01',
                       TIMESTAMP '2020-01-01' + (t.val1 % 3) * INTERVAL 1 DAY,
                       INTERVAL 1 DAY) r(x)",
        )
        .unwrap();
    assert_eq!(out.rows[0][..2], [BigInt(6000), BigInt(2)]);
    assert_eq!(out.rows[0][2].to_string(), "2020-01-02 00:00:00");
}

#[test]
fn timestamp_lateral_steps_and_null_padding() {
    let out = Session::default()
        .execute_one(
            "select i, typeof(x), x from (values (1),(2),(null)) t(i)
         left join generate_series(date '2020-01-01',date '2020-01-03',i*interval 1 day) r(x)
         on x=date '2020-01-02' order by i",
        )
        .unwrap();
    assert_eq!(out.rows.len(), 3);
    assert!(out.rows.iter().all(|r| r[1].to_string() == "TIMESTAMP"));
    assert_eq!(out.rows[0][2].to_string(), "2020-01-02 00:00:00");
    assert_eq!(out.rows[1][2], Null);
    assert_eq!(out.rows[2][2], Null);
}

#[test]
fn timestamp_range_rejects_invalid_bounds_and_steps() {
    for sql in [
        "from range(date '2020-01-01', date '2020-01-02', interval 0 day)",
        "from generate_series(date '2020-01-01', date '2020-01-02', interval '1 day -1 hour')",
        "from range(timestamp 'infinity', date '2020-01-01', interval 1 day)",
        "from range('2020-01-01', '2020-01-02', interval 1 day)",
        "from range(date '2020-01-01', date '2020-01-02')",
        "from range(0) t(i), range(date '2020-01-01', date '2020-01-02', i)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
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
fn mixed_join_scope_does_not_leak_into_projection() {
    let mut db = Session::default();
    let rows = db
        .execute_one("from range(2) a(n), range(a.n) b(x) left join range(2) c(n) on n=0")
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![BigInt(1), BigInt(0), BigInt(0)]]);
    for sql in [
        "select n from range(2) a(n), range(a.n) b(n) join range(2) c(i) on true",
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
fn timestamp_mixed_joins_resolve_outer_and_local_columns() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select a.n,b.x,y from range(3) a(n), range(2) b(x)
         cross join lateral range(timestamp '2020-01-01',
             timestamp '2020-01-01'+(case when a.n=0 then 1 else b.x end)*interval 1 day,
             interval 1 day) r(y) order by all",
        )
        .unwrap();
    assert_eq!(out.rows.len(), 4);
    assert_eq!(out.rows[3][..2], [BigInt(2), BigInt(1)]);
    let out = db
        .execute_one(
            "select a.n,b.n from range(3) a(n),
         generate_series(timestamp '2020-01-01',timestamp '2020-01-01'+a.n*interval 1 day,
             interval 1 day) r(y)
         left join range(2) b(n) on y=timestamp '2020-01-01'+n*interval 1 day order by all",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![BigInt(0), BigInt(0)],
            vec![BigInt(1), BigInt(0)],
            vec![BigInt(1), BigInt(1)],
            vec![BigInt(2), BigInt(0)],
            vec![BigInt(2), BigInt(1)],
            vec![BigInt(2), Null],
        ]
    );
}

#[test]
fn constant_timestamp_join_can_correlate_through_on_alone() {
    let out = Session::default()
        .execute_one(
            "select a.n,i from range(2) a(n), range(1) b(x)
         join lateral range(timestamp '2020-01-01',timestamp '2020-01-03',interval 1 day) r(i)
         on r.i=timestamp '2020-01-01'+a.n*interval 1 day order by all",
        )
        .unwrap();
    assert_eq!(out.rows.len(), 2);
    assert_eq!(out.rows[0][1].to_string(), "2020-01-01 00:00:00");
    assert_eq!(out.rows[1][1].to_string(), "2020-01-02 00:00:00");
}

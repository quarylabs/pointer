use pointer::{Session, Value::*};

#[test]
fn single_column_projection_keeps_hidden_input_and_alias_sort_keys() {
    let result = Session::default()
        .execute_one("select i+10 as n from range(6) t(i) where i>0 order by i%2, -n limit 3")
        .unwrap();
    assert_eq!(result.names, ["n"]);
    assert_eq!(
        result.rows,
        [vec![BigInt(14)], vec![BigInt(12)], vec![BigInt(15)]]
    );
}

#[test]
fn repeated_random_order_reuses_the_last_matching_projection() {
    let batch = Session::default()
        .execute(
            "set threads=1; select setseed(0.42);
         select random() as x from range(3) order by random();
         select random();
         select setseed(0.42);
         select random() as a, random() as b from range(3) order by random() limit 1;
         select random()",
        )
        .unwrap();
    assert_eq!(
        batch[2].rows,
        [
            vec![Real(0.6039073183711521)],
            vec![Real(0.6736244023239688)],
            vec![Real(0.747204143391125)],
        ]
    );
    assert_eq!(batch[3].rows, [vec![Real(0.44176862017860546)]]);
    assert_eq!(
        batch[5].rows,
        [vec![Real(0.6736244023239688), Real(0.329703331670152)]]
    );
    assert_eq!(batch[6].rows, [vec![Real(0.18256470778688086)]]);
}

#[test]
fn distinct_on_reuses_the_projected_random_stream() {
    let batch = Session::default()
        .execute(
            "set threads=1; select setseed(0.42);
         select distinct on (random()) random() as x from range(3) order by random();
         select random()",
        )
        .unwrap();
    assert_eq!(
        batch[2].rows,
        [
            vec![Real(0.6039073183711521)],
            vec![Real(0.6736244023239688)],
            vec![Real(0.747204143391125)],
        ]
    );
    assert_eq!(batch[3].rows, [vec![Real(0.44176862017860546)]]);
}

#[test]
fn scalar_sort_keys_reserve_their_random_stream() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "set threads=1; select setseed(0.42);
        select i from range(3) t(i) order by random(); select random()",
        )
        .unwrap();
    assert_eq!(
        batch[2].rows,
        [vec![BigInt(2)], vec![BigInt(1)], vec![BigInt(0)]]
    );
    assert_eq!(batch[3].rows, [vec![Real(0.44176862017860546)]]);
}

#[test]
fn exists_keeps_only_live_sort_keys_and_their_aliases() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select
        exists((select 1 order by cast('bad' as int)) order by 1),
        exists((select distinct 1 order by cast('bad' as int)) order by 1),
        exists((select distinct on (i) i from range(2) t(i) order by cast('bad' as int)) order by 1),
        exists((select 1 order by (select cast('bad' as int))) order by 1),
        exists(select (select cast('bad' as int)) as bad, 1 as n order by n+1)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true); 5]]);
    assert!(
        db.execute_one(
            "select exists((select distinct on (i) 1 from range(2) t(i)
                        order by cast('bad' as int)) order by 1)"
        )
        .is_err()
    );
    assert!(
        db.execute_one(
            "select exists(select distinct on (i) i from range(2) t(i)
                        order by cast('bad' as int))"
        )
        .is_err()
    );
    assert!(
        db.execute_one(
            "select exists((select distinct cast('bad' as int) order by 1+1) order by 1)"
        )
        .is_err()
    );
    assert!(
        db.execute_one(
            "select exists((select 1 order by (select cast('bad' as int)) limit 1) order by 1)"
        )
        .is_err()
    );
    assert!(
        db.execute_one("select exists(select cast('bad' as int) as a order by a+1)")
            .is_err()
    );
}

#[test]
fn exists_keeps_the_winner_sort_for_non_key_ordering() {
    let mut db = Session::default();
    let guarded = "select distinct on (k) k,v from (values (1,'bad'),(1,'2')) t(k,v)
                   order by if((select 1) is null, v::int, 0)";
    assert_eq!(
        db.execute_one(&format!("select exists(({guarded}) order by v)"))
            .unwrap()
            .rows,
        [vec![Bool(true)]]
    );
    let scalar = "select distinct on (k) k,v from (values (1,2)) t(k,v)
                  order by (select 'bad'::int)";
    assert!(
        db.execute_one(&format!("select exists(({scalar}) order by v)"))
            .is_err()
    );
    assert_eq!(
        db.execute_one(&format!("select exists(({scalar}) order by k)"))
            .unwrap()
            .rows,
        [vec![Bool(true)]]
    );
    let inner = "select distinct on (k) k, v from (values (1,'bad'),(1,'2')) t(k,v)
                 order by v::int";
    for order in ["v", "2,1"] {
        assert!(
            db.execute_one(&format!("select exists(({inner}) order by {order})"))
                .is_err()
        );
    }
    for order in ["k", "1,2"] {
        assert_eq!(
            db.execute_one(&format!("select exists(({inner}) order by {order})"))
                .unwrap()
                .rows,
            [vec![Bool(true)]]
        );
    }
}

#[test]
fn scalar_sort_keys_are_hidden_and_use_the_session_null_order() {
    let mut db = Session::default();
    db.execute(
        "set default_null_order='nulls_first';
                create table strings(a varchar);
                insert into strings values ('13'), ('4'), (null)",
    )
    .unwrap();
    let result = db
        .execute_one("select * from strings order by cast(a as integer)")
        .unwrap();
    assert_eq!(result.names, ["a"]);
    assert_eq!(
        result.rows,
        [vec![Null], vec![Text("4".into())], vec![Text("13".into())]]
    );
    let page = db
        .execute_one(
            "select a as Label from strings
        order by cast(label as integer) desc nulls last, label limit 1 offset 1",
        )
        .unwrap();
    assert_eq!(page.names, ["label"]);
    assert_eq!(page.rows, [vec![Text("4".into())]]);
    for sql in [
        "select * from strings order by cast(a as int), 2 limit 1",
        "select a from strings where false order by missing + 1",
        "select a from strings order by a+1, 0",
        "select a from strings order by 1.5",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn scalar_sort_keys_bind_inputs_before_aliases_and_keep_visible_ordinals() {
    let mut db = Session::default();
    db.execute(
        "create table s(a varchar, id integer);
                insert into s values ('13',1),('4',2),(null,3),('04',4)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one(
            "select id from s order by cast(a as integer) desc nulls last,
                         1 desc limit 2 offset 1"
        )
        .unwrap()
        .rows,
        [vec![Int(4)], vec![Int(2)]]
    );
    for (key, first) in [("id", -4), ("0 + id", -1)] {
        let sql = format!("select -id as id from s order by {key} limit 1");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Int(first)]]);
    }
    assert_eq!(
        db.execute_one(
            "select distinct x from (values (1,1),(1,2),(2,3)) t(x,y)
                         order by -y"
        )
        .unwrap()
        .rows,
        [vec![Int(2)], vec![Int(1)]]
    );
}

#[test]
fn null_order_is_session_local_and_resolved_when_each_statement_runs() {
    let mut db = Session::default();
    let query = "values (1),(null) order by all desc limit 1";
    let batch = db
        .execute(&format!(
            "{query}; set session DEFAULT_NULL_ORDER to 'NuLlS FiRsT'; {query};
        reset session null_order; {query}; pragma null_order = first"
        ))
        .unwrap();
    assert_eq!(batch[0].rows, [vec![Int(1)]]);
    assert_eq!(batch[2].rows, [vec![Null]]);
    assert_eq!(batch[4].rows, [vec![Int(1)]]);
    for invalid in [
        "set default_null_order='unknown'",
        "set default_null_order=last extra",
        "set null_order=last; select 1",
        "set global null_order=last",
        "reset unknown",
    ] {
        assert!(db.execute_one(invalid).is_err(), "{invalid}");
    }
    assert_eq!(db.execute_one(query).unwrap().rows, [vec![Null]]);
    assert_eq!(
        db.connect().execute_one(query).unwrap().rows,
        [vec![Int(1)]]
    );
}

#[test]
fn null_order_applies_to_windows_and_table_top_n() {
    let mut db = Session::default();
    let results = db
        .execute(
            "create table t(i int); insert into t values (1),(null),(2);
         set null_order=postgres;
         select i, rank() over(order by i desc) as r from t order by r;
         select i from t order by i desc limit 1;
         set null_order=default;
         select i from t order by i desc limit 1",
        )
        .unwrap();
    assert_eq!(
        results[3].rows,
        [
            vec![Null, Int(1)],
            vec![Int(2), Int(2)],
            vec![Int(1), Int(3)]
        ]
    );
    assert_eq!(results[4].rows, [vec![Null]]);
    assert_eq!(results[6].rows, [vec![Int(2)]]);
}

#[test]
fn null_order_modes_follow_each_keys_direction_unless_explicit() {
    let mut db = Session::default();
    for (mode, asc_first, desc_first) in [
        ("nulls_first", true, true),
        ("null last", false, false),
        ("sqlite", true, false),
        ("mysql", true, false),
        ("nulls_first_on_asc_last_on_desc", true, false),
        ("postgres", false, true),
        ("nulls_last_on_asc_first_on_desc", false, true),
    ] {
        db.execute_one(&format!("set default_null_order='{mode}'"))
            .unwrap();
        let rows = db
            .execute_one("values (1,1),(null,1),(1,null),(null,null) order by 1 asc, 2 desc")
            .unwrap()
            .rows;
        assert_eq!(rows[0][0] == Null, asc_first, "{mode}");
        assert_eq!(rows[0][1] == Null, desc_first, "{mode}");
        let rows = db.execute_one(
            "select * from (select null as i union all select 1 order by i nulls last limit 1) t
             union all select null order by 1 desc nulls first"
        ).unwrap().rows;
        assert_eq!(rows, [vec![Null], vec![Int(1)]], "{mode}");
    }
}

#[test]
fn from_first_distinct_requires_explicit_select() {
    let mut db = Session::default();
    db.execute("create table t(x int); insert into t values (1),(1),(2)")
        .unwrap();
    for sql in [
        "from t distinct",
        "from t s distinct",
        "from t distinct order by x limit 2",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("from t order by x limit 2").unwrap().rows,
        [vec![Int(1)], vec![Int(1)]]
    );
    assert_eq!(
        db.execute_one("from t s select distinct x order by x limit 2")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(2)]]
    );
}

#[test]
fn distinct_compares_complete_projected_rows() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select distinct x % 2 as k, y from
         (values (1,null),(3,null),(1,2),(3,2),(2,2),(null,null),(null,null)) t(x,y)
         order by all",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(0), Int(2)],
            vec![Int(1), Int(2)],
            vec![Int(1), Null],
            vec![Null, Null]
        ]
    );
}

#[test]
fn distinct_precedes_top_n_and_stays_local_to_each_select() {
    let mut db = Session::default();
    db.execute("create table t(x int); insert into t values (2),(1),(2),(1),(3)")
        .unwrap();
    assert_eq!(
        db.execute_one("select distinct * from t order by x limit 2")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(2)]]
    );
    assert_eq!(
        db.execute_one("select distinct count(*) from t group by x union all select 2 order by 1")
            .unwrap()
            .rows,
        [vec![BigInt(1)], vec![BigInt(2)], vec![BigInt(2)]]
    );
    assert_eq!(
        db.execute_one("select distinct x from t order by x limit 1 offset 1")
            .unwrap()
            .rows,
        [vec![Int(2)]]
    );
    assert_eq!(
        db.execute_one("select distinct on (x) x from t order by x")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(2)], vec![Int(3)]]
    );
}

#[test]
fn distinct_on_orders_before_selection_and_outer_filtering() {
    let mut db = Session::default();
    db.execute("create table foo(a int, b int); insert into foo values (1,1),(2,1),(2,2)")
        .unwrap();
    let inner = "select distinct on (a) a,b from foo order by a,b desc";
    assert_eq!(
        db.execute_one(&format!("select * from ({inner}) sub"))
            .unwrap()
            .rows,
        [vec![Int(1), Int(1)], vec![Int(2), Int(2)]]
    );
    assert_eq!(
        db.execute_one(&format!("select * from ({inner}) sub where b <> 2"))
            .unwrap()
            .rows,
        [vec![Int(1), Int(1)]]
    );
    assert_eq!(
        db.execute_one("select distinct on (1) * from foo order by a desc,b desc limit 1 offset 1")
            .unwrap()
            .rows,
        [vec![Int(1), Int(1)]]
    );
    assert_eq!(
        db.execute_one("select distinct on (a) * from foo union all select 3,3 order by b desc,a")
            .unwrap()
            .rows,
        [
            vec![Int(3), Int(3)],
            vec![Int(1), Int(1)],
            vec![Int(2), Int(1)]
        ]
    );
}

#[test]
fn distinct_on_resolves_mixed_case_window_aliases_before_inputs() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select distinct on (Rn) k, row_number() over (order by k) as Rn
                        from (values (1,0),(1,0)) t(k,rn) order by 2"
        )
        .unwrap()
        .rows,
        [vec![Int(1), Int(1)], vec![Int(1), Int(2)]]
    );
}

#[test]
fn distinct_on_binds_hidden_keys_without_exposing_them() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select distinct on (i) i from range(3) t(i) order by i+1 desc")
            .unwrap()
            .rows,
        [vec![BigInt(2)], vec![BigInt(1)], vec![BigInt(0)]]
    );
    assert_eq!(
        db.execute_one(
            "select distinct on (k) v from (values (1,2),(1,4),(2,3)) t(k,v)
                        order by v + 1 desc"
        )
        .unwrap()
        .rows,
        [vec![Int(4)], vec![Int(3)]]
    );
    let result = db
        .execute_one(
            "select * from (select distinct on (t.k+1, label) v, tag as label
         from (select * from (values (1,1,0),(1,2,0),(1,3,1)) s(k,v,tag) order by v desc) t
         ) d order by v",
        )
        .unwrap();
    assert_eq!(result.names, ["v", "label"]);
    assert_eq!(result.rows, [vec![Int(2), Int(0)], vec![Int(3), Int(1)]]);
    assert_eq!(
        db.execute_one("select distinct on (k) * from (values(null,1),(null,null),(2,5),(2,4)) t(k,v) order by 2 nulls first")
            .unwrap().rows,
        [vec![Null, Null], vec![Int(2), Int(4)]]
    );
    for sql in [
        "select distinct on () 1",
        "select distinct on (2) 1",
        "select distinct on (missing) 1",
        "select distinct on (k) v from (values(1,2)) t(k,v) order by 2",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn offset_slices_each_query_after_ordering() {
    let mut db = Session::default();
    for clause in ["limit 2 offset 1", "offset 1 limit 2"] {
        let sql = format!(
            "select x,k from (values (3,1),(2,2),(1,2),(4,3),(5,1)) t(x,k)
             order by k desc {clause}"
        );
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            [vec![Int(2), Int(2)], vec![Int(1), Int(2)]]
        );
    }
    let out = db
        .execute_one(
            "select * from (select 1 union all select 3 union all select 2 offset 1) t
         order by 1 offset 1",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(3)]]);
}

#[test]
fn offset_bounds_and_invalid_modifiers() {
    let mut db = Session::default();
    for clause in [
        "offset 2",
        "limit 0 offset 1",
        "order by 1 limit 2 offset 9223372036854775807",
    ] {
        let sql = format!("values (2),(1) {clause}");
        assert!(db.execute_one(&sql).unwrap().rows.is_empty());
    }
    let out = db
        .execute_one("values (2),(1) order by 1 limit 9223372036854775807 offset 1")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(2)]]);
    for clause in [
        "offset",
        "offset -1",
        "offset 1 offset 2",
        "offset 9223372036854775808",
    ] {
        assert!(db.execute_one(&format!("select 1 {clause}")).is_err());
    }
}

#[test]
fn order_by_all_distinguishes_quoted_alias() {
    let mut db = Session::default();
    let select = r#"select x, y as "all" from (values (1,2),(2,1)) t(x,y)"#;
    for (key, first) in [
        ("all", vec![Int(1), Int(2)]),
        (r#""all", x"#, vec![Int(2), Int(1)]),
    ] {
        let sql = format!("{select} order by {key} limit 1");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [first]);
    }
}

#[test]
fn full_join_preserves_unmatched_rows_and_duplicates() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select * from (values (1),(2),(null)) a(x)
        full outer join (values (2),(2),(3),(null)) b(y) on x=y
        order by all desc nulls first",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Null, Null],
            vec![Null, Null],
            vec![Null, Int(3)],
            vec![Int(2), Int(2)],
            vec![Int(2), Int(2)],
            vec![Int(1), Null],
        ]
    );
    assert_eq!(
        db.execute_one("select * from range(0) a(x) right join range(1) b(y) on true")
            .unwrap()
            .rows,
        [vec![Null, BigInt(0)]]
    );
}

#[test]
fn join_filters_before_padding_and_where_after() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select a.x, count(b.y) from range(3) a(x)
        left outer join range(3) b(y) on x=y and y>0
        cross join range(2) c(z) where y is null group by x",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(0), BigInt(0)]]);
    assert_eq!(
        db.execute_one(
            "select * from range(1) a(x) left join range(0) b(y) on true
        inner join range(1) c(z) on x=z"
        )
        .unwrap()
        .rows,
        [vec![BigInt(0), Null, BigInt(0)]]
    );
}

#[test]
fn existence_joins_only_expose_left_columns() {
    let mut db = Session::default();
    for (kind, expected) in [("semi", vec![Int(1), Int(1)]), ("anti", vec![Int(2), Null])] {
        let sql = format!(
            "select * from (values (1),(1),(2),(null)) a(x)
            {kind} join (values (1),(1),(null)) b(y) on x=y order by all"
        );
        let out = db.execute_one(&sql).unwrap();
        assert_eq!(out.names, ["x"]);
        assert_eq!(
            out.rows,
            expected.into_iter().map(|x| vec![x]).collect::<Vec<_>>()
        );
    }
}

#[test]
fn join_binding_and_limits() {
    for sql in [
        "select * from range(0) a join range(1) b on missing=0",
        "select * from range(1) a join range(1) b on range=0",
        "select b.y from range(1) a semi join range(1) b(y) on true",
        "select * from range(1) a join range(1) b",
        "select * from range(1) a join range(1) b on 1",
        "select * from range(1001) a join range(1000) b on false",
        "select * from range(1) order by all, 1",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn division_has_numeric_output_after_filtering() {
    let mut db = Session::default();
    let sql = "create table t as select x/2 as y from (values (3,1),('bad',0)) r(x,i) where i=1";
    assert_eq!(
        db.execute_one(sql).unwrap_err().to_string(),
        "invalid numeric cast"
    );
    db.execute_one(
        "create table t as select x/2 as y from (values (3,1),('4',0)) r(x,i) where i=1",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select y from t").unwrap().rows,
        [vec![Real(1.5)]]
    );
}

#[test]
fn floating_point_text_uses_signed_two_digit_minimum_exponents() {
    let result = Session::default()
        .execute_one(
            "select 1e300::double::varchar, '-1.25e16'::float::varchar,
                    1e-5::float::varchar, '-2.5e-9'::double::varchar,
                    1e-10::double::varchar, 5e-324::double::varchar,
                    1e15::double::varchar, 1e-4::float::varchar,
                    '-0'::double::varchar, 'inf'::float::varchar",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Text("1e+300".into()),
            Text("-1.25e+16".into()),
            Text("1e-05".into()),
            Text("-2.5e-09".into()),
            Text("1e-10".into()),
            Text("5e-324".into()),
            Text("1000000000000000.0".into()),
            Text("0.0001".into()),
            Text("-0.0".into()),
            Text("inf".into()),
        ]]
    );
}

#[test]
fn filters_guard_casts_on_rejected_rows() {
    let sql = "select x from (values ('bad'),('2')) r(x) where x <> 'bad' and x::int > 1";
    assert_eq!(
        Session::default().execute_one(sql).unwrap().rows,
        [vec![Text("2".into())]]
    );
}

#[test]
fn grouping_normalizes_numeric_width_before_projection() {
    for rows in ["(3),(3e0)", "(3e0),(3)"] {
        let sql = format!("select x//2,count(*) from (values {rows}) r(x) group by x");
        assert_eq!(
            Session::default().execute_one(&sql).unwrap().rows,
            [vec![Real(1.5), BigInt(2)]]
        );
        let filtered = format!(
            "select x//2,min(x//2),count(*) from (values {rows}) r(x) where x//2=1 group by x"
        );
        assert_eq!(
            Session::default().execute_one(&filtered).unwrap().rows,
            [vec![Real(1.5), Real(1.0), BigInt(1)]]
        );
        let derived = format!(
            "select k//2,m//2 from (select x as k,min(x) as m from (values {rows}) r(x) group by x) q"
        );
        assert_eq!(
            Session::default().execute_one(&derived).unwrap().rows,
            [vec![Real(1.5), Real(1.5)]]
        );
    }
}

#[test]
fn inclusive_integer_series() {
    let mut db = Session::default();
    for (args, expected) in [
        ("2", vec![0, 1, 2]),
        ("4, 19, 5", vec![4, 9, 14, 19]),
        ("4, 18, 5", vec![4, 9, 14]),
        ("3, -3, -2", vec![3, 1, -1, -3]),
        ("3, -2, -2", vec![3, 1, -1]),
        ("7, 7, -3", vec![7]),
        ("5, 1", vec![]),
        ("1, 5, -2", vec![]),
        ("null", vec![]),
    ] {
        let out = db
            .execute_one(&format!(
                "select generate_series.generate_series from GENERATE_SERIES({args})"
            ))
            .unwrap();
        assert_eq!(out.names, ["generate_series"]);
        assert_eq!(
            out.rows,
            expected
                .into_iter()
                .map(|n| vec![BigInt(n)])
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(
        db.execute_one("select t.x from generate_series(1, 2) t(x) where x > 1")
            .unwrap()
            .rows,
        [vec![BigInt(2)]]
    );
    assert!(
        db.execute_one("select * from range(7, 7, -3)")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn series_bounds_and_materialization_limit() {
    let mut db = Session::default();
    for args in [
        "",
        "1,2,3,4",
        "1,1,0",
        "1.5",
        "0,1000000",
        "1000000,0,-1",
        "-2147483647,2147483647",
    ] {
        assert!(
            db.execute_one(&format!("select * from generate_series({args}) limit 1"))
                .is_err(),
            "{args}"
        );
    }
    for (args, expected) in [
        (
            "-2147483647,2147483647,2147483647",
            vec![-2147483647, 0, 2147483647],
        ),
        ("0,-2147483647-1,-2147483647-1", vec![0, i32::MIN]),
    ] {
        assert_eq!(
            db.execute_one(&format!("select * from generate_series({args})"))
                .unwrap()
                .rows,
            expected
                .into_iter()
                .map(|n| vec![BigInt(n.into())])
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(
        db.execute_one("select count(*) from generate_series(1,1000000)")
            .unwrap()
            .rows,
        [vec![BigInt(1000000)]]
    );
}

#[test]
fn stepped_ranges_and_conjunctions() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select i from range(7,-2,-3) t(i) where i > 1 and i < 7")
            .unwrap()
            .rows,
        [vec![BigInt(4)]]
    );
    assert_eq!(
        db.execute_one("select * from range(-2147483647,2147483647,2147483647)")
            .unwrap()
            .rows,
        [vec![BigInt(-2147483647)], vec![BigInt(0)]]
    );
    assert_eq!(
        db.execute_one("select null and false, true and null, 1=1 and 2>1 and true")
            .unwrap()
            .rows,
        [vec![Bool(false), Null, Bool(true)]]
    );
    for args in ["5,1", "1,5,-1", "4,4,2", "null,5,1"] {
        assert!(
            db.execute_one(&format!("select * from range({args})"))
                .unwrap()
                .rows
                .is_empty()
        );
    }
    for args in ["1,2,0", "0,2000001,2", "1,2,3,4", "null,missing"] {
        assert!(
            db.execute_one(&format!("select * from range({args})"))
                .is_err()
        );
    }
}

#[test]
fn create_as_preserves_empty_and_nullable_types_atomically() {
    let mut db = Session::default();
    db.execute(
        "create table t as select i, 'x' as s from range(1,4) r(i) limit 0;
                insert into t values ('3',4);
                create table u as select null::double as d union all select i from t;
                insert into u values (1.5)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![BigInt(3), Text("4".into())]]
    );
    assert_eq!(
        db.execute_one("select * from u").unwrap().rows,
        [vec![Null], vec![Real(3.)], vec![Real(1.5)]]
    );
    for sql in [
        "create table t as select 1",
        "create table bad as select 1 as a,2 as a",
        "create table bad as select 1//0",
        "select * from bad",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn grouped_states_follow_filters_and_projection_order() {
    let mut db = Session::default();
    db.execute("create table t as select * from (values (1,4),(1,null),(1,0),(null,3),(null,2)) r(k,v);
                create table g as select count(v) as n,k,min(v) as m,count() as total,k+1 as next_k from t
                where v is null group by t.k").unwrap();
    assert_eq!(
        db.execute_one("select * from g").unwrap().rows,
        [vec![BigInt(0), Int(1), Null, BigInt(1), Int(2)]]
    );
    assert_eq!(
        db.execute_one("select k,count(*),min(v) from t where v>0 group by k order by k")
            .unwrap()
            .rows,
        [
            vec![Int(1), BigInt(1), Int(4)],
            vec![Null, BigInt(2), Int(2)]
        ]
    );
    assert_eq!(db.execute_one("select count(*) from (select k from t group by k union all select k from t group by k) q limit 9223372036854775807").unwrap().rows,[vec![BigInt(4)]]);
    assert!(
        db.execute_one("select count(*) from t where false group by k")
            .unwrap()
            .rows
            .is_empty()
    );
    for sql in [
        "select v from t where false group by k",
        "select * from t group by k",
        "select k from t group by missing",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn numeric_group_equality_matches_sorting() {
    let mut db = Session::default();
    assert_eq!(db.execute_one("select count() from (values (0),(-0.0),(0//1),(0/0),(-0.0/0)) t(x) group by x order by 1").unwrap().rows,[vec![BigInt(2)],vec![BigInt(3)]]);
}

#[test]
fn nan_sorts_above_infinity_and_compares_equal() {
    let mut db = Session::default();
    let out = db
        .execute_one("values (0/0), (null), (1/0), (2) order by 1")
        .unwrap();
    assert_eq!(out.rows[0], [Int(2)]);
    assert_eq!(out.rows[1], [Real(f64::INFINITY)]);
    assert!(matches!(out.rows[2][0], Real(v) if v.is_nan()));
    assert_eq!(out.rows[3], [Null]);
    assert_eq!(
        db.execute_one("select min(x), min(x = x) from (values (0/0), (2)) t(x)")
            .unwrap()
            .rows,
        [vec![Int(2), Bool(true)]]
    );
}

#[test]
fn range_and_filtered_aggregates() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select count(*) as n, count(x), min(x), min(-i)
        from range(4) as r(i), (values (null), (7), (3)) as t(x) where i > 1",
        )
        .unwrap();
    assert_eq!(out.names[0], "n");
    assert_eq!(out.rows, [vec![BigInt(6), BigInt(4), Int(3), BigInt(-3)]]);
    for source in [
        "range(0)",
        "range(-3)",
        "range(null)",
        "range(5) where range < 0",
    ] {
        assert_eq!(
            db.execute_one(&format!("select count(), min(1) from {source}"))
                .unwrap()
                .rows,
            [vec![BigInt(0), Null]]
        );
    }
    assert_eq!(
        db.execute_one(
            "select count(*), min(range) from
        (select * from range(5) union all select * from range(3) order by 1 desc limit 3) t"
        )
        .unwrap()
        .rows,
        [vec![BigInt(3), BigInt(2)]]
    );
    assert_eq!(
        db.execute_one("select count(null), min(null), min('b') from range(2)")
            .unwrap()
            .rows,
        [vec![BigInt(0), Null, Text("b".into())]]
    );
    for sql in [
        "select min(missing) from range(0)",
        "select count(*), range from range(2)",
        "select min(*) from range(1)",
        "select * from range(1000001)",
        "select count(*) from range(1001), range(1000)",
        "select * from range(1.5)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn sort_union_then_limit() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select 2 as a, 4 as b union all select null, 5 union all
        select 2 as x, 3 as y union all select 1, 6 order by x desc, 2 asc limit 3",
        )
        .unwrap();
    assert_eq!(result.names, ["a", "b"]);
    assert_eq!(
        result.rows,
        [
            vec![Int(2), Int(3)],
            vec![Int(2), Int(4)],
            vec![Int(1), Int(6)]
        ]
    );
    assert_eq!(
        db.execute_one("values (2),(null),(4) order by 1 desc nulls first limit 2")
            .unwrap()
            .rows,
        [vec![Null], vec![Int(4)]]
    );
    for sql in [
        "select 1 as x, 2 union all select 3, 4 as x order by x",
        "select 1 order by 0",
        "select 1 order by 2",
        "select 1 limit -1",
        "values (1), ('a') order by 1",
        "select 1 order by 1 nulls",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn changed_inputs_and_nulls() {
    let mut db = Session::default();
    db.execute(
        "create table sales(id int, amount double, label varchar);
 insert into sales values (3,8.5,'alpha'),(6,NULL,'beta'),(12,-4,'gamma');",
    )
    .unwrap();
    let o = db
        .execute_one("select label, amount*2 as total from sales where amount < 0")
        .unwrap();
    assert_eq!(o.names, ["label", "total"]);
    assert_eq!(o.rows, [vec![Text("gamma".into()), Real(-8.)]]);
    assert_eq!(
        db.execute_one("select id, amount+2 from sales where amount is null")
            .unwrap()
            .rows,
        [vec![Int(6), Null]]
    );
    assert!(Session::default().execute("select * from sales").is_err());
}

#[test]
fn failed_inserts_are_atomic_and_names_bind_on_empty_tables() {
    let mut db = Session::default();
    db.execute("create table t(x integer)").unwrap();
    for sql in [
        "insert into t values (2),('oops')",
        "insert into t values (1,2)",
        "select missing from t",
        "select x from t a, t b",
        "select * from absent",
        "create table t(y float)",
        "select * from t order by missing",
        "select 1 union all select 2,3",
        "select 2147483647+1",
        "select 'bad'::int",
        "insert into t values (1) trailing",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    assert!(db.execute_one("select x from t").unwrap().rows.is_empty());
}

#[test]
fn expressions_and_derived_tables() {
    let mut db = Session::default();
    let out=db.execute_one("select a.x*b.y as n from (values (3),(5)) as a(x), values (7) b(y) where a.x >= 5 union all select z from (select -17 // 3 as z) as nested").unwrap();
    assert_eq!(out.rows, [vec![Int(35)], vec![Int(-5)]]);
    assert_eq!(
        db.execute_one("select 9+3/2, (9+3)//2, abs(-8)")
            .unwrap()
            .rows,
        [vec![Real(10.5), Int(6), Int(8)]]
    );
}

#[test]
fn floating_ties_round_even() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (2.5::double),(-2.5::float),(3.5::double)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(2)], vec![Int(-2)], vec![Int(4)]]
    );
}

#[test]
fn narrowing_overflow_rejects_insert() {
    let mut db = Session::default();
    db.execute("create table t(f float)").unwrap();
    assert!(
        db.execute("insert into t values (1),(1e40::double)")
            .is_err()
    );
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
}

#[test]
fn integer_division_by_zero_is_an_error() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select 5//0").unwrap_err(),
        "Division by zero"
    );
    assert_eq!(
        db.execute_one("select null//0,1/0").unwrap().rows,
        [vec![Null, Real(f64::INFINITY)]]
    );
}

#[test]
fn quoted_dots_are_not_qualifiers() {
    let mut db = Session::default();
    db.execute(r#"create table a(b int,"a.b" int);insert into a values (2,3)"#)
        .unwrap();
    let result = db
        .execute_one(r#"select "a.b",a.b,a."a.b" from a"#)
        .unwrap();
    assert_eq!(result.names, ["a.b", "b", "a.b"]);
    assert_eq!(result.rows, [vec![Int(3), Int(2), Int(3)]]);
}

#[test]
fn float_operations_keep_single_precision() {
    let mut db = Session::default();
    let out = db
        .execute_one("select abs(-16777216::float)+1::float,1::float/3::float")
        .unwrap();
    assert_eq!(out.rows, [vec![Float(16777216.), Float(1. / 3.)]]);
}

#[test]
fn projected_page_rejects_list_sort_keys() {
    let mut db = Session::default();
    db.execute_one("create table lists as select regexp_extract_all('ab','.') as xs from range(2)")
        .unwrap();
    let sql = "select xs from lists order by xs";
    let error = db.execute_one(sql).unwrap_err();
    assert_eq!(
        db.execute_one(&format!("{sql} limit 1 offset 1"))
            .unwrap_err(),
        error
    );
}

#[test]
fn projected_page_rejects_ambiguous_columns() {
    let mut db = Session::default();
    db.execute_one("create table dup as select row_number() over () as X, 2 as x")
        .unwrap();
    let sql = "select x from dup order by x";
    let error = db.execute_one(sql).unwrap_err();
    assert_eq!(error, "ambiguous column x");
    assert_eq!(
        db.execute_one(&format!("{sql} limit 1")).unwrap_err(),
        error
    );
}

#[test]
fn ordered_column_pages_match_full_sort_across_ties() {
    let mut db = Session::default();
    db.execute(
        "create table pages(k int, id int, unused int);
        insert into pages select i%4, i, 0 from range(128) t(i);
        insert into pages values (null,128,0),(null,129,0)",
    )
    .unwrap();
    for order in ["k nulls first", "2 desc", "k desc, id desc", "all"] {
        let sql = format!("select id, k from pages order by {order}");
        let full = db.execute_one(&sql).unwrap();
        for skip in [0, 1, 31, 64, 125, 129, 130, 131] {
            let out = db
                .execute_one(&format!("{sql} limit 5 offset {skip}"))
                .unwrap();
            assert_eq!(out.names, full.names);
            assert_eq!(out.rows, full.rows[skip.min(130)..(skip + 5).min(130)]);
        }
    }
    assert!(
        db.execute_one("select id from pages order by 2 limit 1 offset 1")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select id from pages order by id limit 1 offset 9223372036854775807")
            .unwrap()
            .rows
            .len(),
        0
    );
}

#[test]
fn stored_top_n_preserves_ties_and_does_not_change_the_table() {
    let mut db = Session::default();
    db.execute_one("create table t as select * from (values (2,'a'),(2,'b'),(null,'c'),(1,'d'),(2,'e')) v(x,y)").unwrap();
    let original = db.execute_one("select * from t").unwrap();
    for order in ["x desc nulls first", "1", "all desc", "x, y desc"] {
        let sql = format!("select * from t order by {order}");
        let full = db.execute_one(&sql).unwrap();
        for k in [0, 1, 2, 4, 5, 64, 65] {
            let result = db.execute_one(&format!("{sql} limit {k}")).unwrap();
            assert_eq!(result.names, full.names);
            assert_eq!(result.rows, full.rows[..k.min(full.rows.len())]);
            for offset in [1, 2, 5, 64, 65] {
                let page = db
                    .execute_one(&format!("{sql} limit {k} offset {offset}"))
                    .unwrap();
                let start = offset.min(full.rows.len());
                assert_eq!(
                    page.rows,
                    full.rows[start..(start + k).min(full.rows.len())]
                );
            }
        }
    }
    assert!(
        db.execute_one("select * from t order by missing limit 0")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        original.rows
    );
}

#[test]
fn limited_sort_matches_stable_full_sort() {
    let mut db = Session::default();
    for order in ["a desc nulls first", "a, b desc", "a desc, b"] {
        let sql = format!(
            "select * from (values (2,0),(2,1),(1,2),(null,3),(3,4),(2,5),(null,6)) t(a,b) order by {order}"
        );
        let full = db.execute_one(&sql).unwrap();
        for k in 0..=full.rows.len() {
            let limited = db.execute_one(&format!("{sql} limit {k}")).unwrap();
            assert_eq!(limited.rows, full.rows[..k]);
        }
    }
    assert!(
        db.execute_one("values (1), ('bad') order by 1 limit 1")
            .is_err()
    );
}

#[test]
fn identity_grouping_keeps_first_occurrence_without_mutating_source() {
    let mut db = Session::default();
    db.execute_one("create table t as select * from (values (2),(null),(2),(1),(null)) v(x)")
        .unwrap();
    let grouped = db.execute_one("select x as y from t group by x").unwrap();
    assert_eq!(grouped.names, ["y"]);
    assert_eq!(grouped.rows, [vec![Int(2)], vec![Null], vec![Int(1)]]);
    assert_eq!(db.execute_one("select * from t").unwrap().rows.len(), 5);
    let widened = db
        .execute_one("select * from (values (1),(1.0),(2)) v(x) group by x")
        .unwrap();
    assert_eq!(widened.rows, [vec![Real(1.0)], vec![Real(2.0)]]);
}

#[test]
fn small_results_release_scan_capacity() {
    let mut db = Session::default();
    db.execute_one("create table t as select i % 2 as x from range(4096) r(i)")
        .unwrap();
    for output in db
        .execute("select * from t group by x; select * from t order by x limit 2")
        .unwrap()
    {
        assert_eq!(output.rows.len(), 2);
        assert!(output.rows.capacity() < 4096);
    }
}

#[test]
fn distinct_aggregates_keep_separate_inputs_and_groups() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select k, count(distinct x), min(distinct x), max(distinct x),
         sum(distinct x), product(distinct x), sum(x), product(x),
         sum(distinct y), sum(distinct x%2), sum(distinct x)
         from (values (1,2,3),(2,2,4),(1,2,4),(1,3,3),(2,null,4),(3,null,null)) t(k,x,y)
         group by k order by k",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![
                Int(1),
                BigInt(2),
                Int(2),
                Int(3),
                HugeInt(5),
                Real(6.),
                HugeInt(7),
                Real(12.),
                HugeInt(7),
                HugeInt(1),
                HugeInt(5)
            ],
            vec![
                Int(2),
                BigInt(1),
                Int(2),
                Int(2),
                HugeInt(2),
                Real(2.),
                HugeInt(2),
                Real(2.),
                HugeInt(4),
                HugeInt(0),
                HugeInt(2)
            ],
            vec![
                Int(3),
                BigInt(0),
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null
            ],
        ]
    );
}

#[test]
fn distinct_aggregates_use_input_equality_and_declared_types() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select count(distinct x), min(distinct x), max(distinct x),
         sum(distinct x), product(distinct x), min(distinct s), max(distinct s)
         from (values (2,'b'),(2.0,'a'),(3,'b'),(null,null)) t(x,s)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            BigInt(2),
            Real(2.),
            Real(3.),
            Real(5.),
            Real(6.),
            Text("a".into()),
            Text("b".into())
        ]]
    );
    assert_eq!(
        db.execute_one(
            "select count(distinct x), sum(distinct x), product(distinct x)
         from (values (0),(-0.0),(3),(null)) t(x)"
        )
        .unwrap()
        .rows,
        [vec![BigInt(2), Real(3.), Real(0.)]]
    );
    assert_eq!(
        db.execute_one("select sum(distinct x) from (values (2147483647),(2147483647)) t(x)")
            .unwrap()
            .rows,
        [vec![HugeInt(i32::MAX.into())]]
    );
}

#[test]
fn distinct_aggregates_bind_even_on_empty_inputs() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select count(distinct x), min(distinct x), max(distinct x),
         sum(distinct x), product(distinct x) from range(1) t(x) where false"
        )
        .unwrap()
        .rows,
        [vec![BigInt(0), Null, Null, Null, Null]]
    );
    for expr in [
        "product(distinct 'a')",
        "sum(distinct 'a')",
        "min(distinct missing)",
        "count(distinct *)",
        "max(distinct)",
        "sum(distinct x,x)",
    ] {
        assert!(
            db.execute_one(&format!("select {expr} from range(0) t(x)"))
                .is_err(),
            "{expr}"
        );
    }
}

#[test]
fn distinct_keys_span_small_integers_and_other_values() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select count(distinct x),sum(distinct x),product(distinct x)
         from (values (-1),(63),(64),(63.0),(64.0),(-1.0),(0.5),(0.5)) t(x)"
        )
        .unwrap()
        .rows,
        [vec![BigInt(4), Real(126.5), Real(-2016.)]]
    );
    assert_eq!(
        db.execute_one(
            "select count(distinct x) from (values (0/0),(-0.0/0),('NaN'::double)) t(x)"
        )
        .unwrap()
        .rows,
        [vec![BigInt(1)]]
    );
}

#[test]
fn integer_scan_filters_keep_aliases_duplicates_nulls_and_join_scope() {
    let mut db = Session::default();
    db.execute(
        "create table items(k int, v int);
        insert into items values (null,1),(2,2),(3,0),(2,4)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select 8 // y from items t(x,y) where 2=t.x")
            .unwrap()
            .rows,
        [vec![Int(4)], vec![Int(2)]]
    );
    assert_eq!(
        db.execute_one("select count(*) from items where k=9")
            .unwrap()
            .rows,
        [vec![BigInt(0)]]
    );
    assert_eq!(
        db.execute_one("select a.v from items a join items b on a.v=b.v where b.k=2 order by 1")
            .unwrap()
            .rows,
        [vec![Int(2)], vec![Int(4)]]
    );
}

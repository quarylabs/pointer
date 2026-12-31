use pointer::{Session, Value::*};

// Exact DOUBLE values from DuckDB 0a7e8df597, threads=1.
#[test]
fn one_stream_per_expression_not_per_row() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "set threads=1; select setseed(0.42);
         select random(), random() from range(3);
         select random();
         select setseed(0.42);
         select setseed(1), random();
         select random()",
        )
        .unwrap();
    assert_eq!(batch[1].rows, [vec![Null]]);
    assert_eq!(
        batch[2].rows,
        [
            vec![Real(0.747204143391125), Real(0.44176862017860546)],
            vec![Real(0.6736244023239688), Real(0.329703331670152)],
            vec![Real(0.6039073183711521), Real(0.4871374818343004)],
        ]
    );
    assert_eq!(batch[3].rows, [vec![Real(0.18256470778688086)]]);
    assert_eq!(batch[5].rows, [vec![Null, Real(0.747204143391125)]]);
    assert_eq!(batch[6].rows, [vec![Real(0.3813766623476982)]]);
}

#[test]
fn seed_belongs_to_the_connection_not_the_catalog_or_transaction() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("select setseed(0.42); prepare r as select random()")
        .unwrap();
    b.execute("prepare s as select setseed(?); execute s(-1)")
        .unwrap();
    a.execute_one("begin").unwrap();
    assert_eq!(
        a.execute_one("execute r").unwrap().rows,
        [vec![Real(0.747204143391125)]]
    );
    a.execute_one("rollback").unwrap();
    assert_eq!(
        b.execute_one("select random()").unwrap().rows,
        [vec![Real(0.8060448097461073)]]
    );
    assert_eq!(
        a.execute_one("execute r").unwrap().rows,
        [vec![Real(0.44176862017860546)]]
    );
}

#[test]
fn last_seed_wins_and_null_does_not_reset() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "select setseed(a) from (values (-0.1),(0.0),(0.1)) t(a);
         select setseed(null); select random()",
        )
        .unwrap();
    assert_eq!(batch[0].rows, [vec![Null], vec![Null], vec![Null]]);
    assert_eq!(batch[1].rows, [vec![Null]]);
    assert_eq!(batch[2].rows, [vec![Real(0.2729035806672899)]]);
}

#[test]
fn invalid_calls_do_not_reset_the_stream() {
    let mut db = Session::default();
    db.execute_one("select setseed(0)").unwrap();
    for arg in [
        "1.1",
        "-1.1",
        "'NaN'::double",
        "'inf'::double",
        "'-inf'::double",
    ] {
        let error = db
            .execute_one(&format!("select setseed({arg})"))
            .unwrap_err();
        assert!(error.contains("between -1.0 and 1.0"), "{error}");
    }
    for sql in [
        "select random(1)",
        "select setseed()",
        "select setseed(1,2)",
        "select setseed(true)",
        "select setseed('bad')",
        "select setseed('0.42'::varchar)",
        "create table t(a double default random())",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.31631418908424774)]]
    );
}

#[test]
fn qualify_cannot_re_evaluate_a_volatile_alias() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.42)").unwrap();
    for expr in [
        "random()",
        "abs(random())",
        "if(true, random(), 0)",
        "setseed(0)",
    ] {
        let sql = format!("select {expr} r, row_number() over() from range(10) qualify r<0.5");
        assert!(db.execute_one(&sql).unwrap_err().contains("side effects"));
    }
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.747204143391125)]]
    );
    db.execute_one("select random() r, row_number() over() n from range(10) qualify n=1")
        .unwrap();
}

#[test]
fn variable_names_cannot_hide_volatile_defaults() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.42)").unwrap();
    for expr in ["random()", "setseed(0)"] {
        let sql = format!("create table t(i int default getvariable(cast({expr} as varchar)))");
        assert!(
            db.execute_one(&sql)
                .unwrap_err()
                .contains("constant VARCHAR")
        );
    }
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.747204143391125)]]
    );
}

#[test]
fn case_streams_follow_when_then_else_order() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "select setseed(0.42);
        select case when random()>0.5 and i=0 then random() else random() end from range(2) t(i)",
        )
        .unwrap();
    assert_eq!(
        batch[1].rows,
        [
            vec![Real(0.44176862017860546)],
            vec![Real(0.18256470778688086)]
        ]
    );
}

#[test]
fn negation_skips_volatile_folding_but_widens_constant_minima() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.42)").unwrap();
    assert_eq!(
        db.execute_one(
            "select -random(), -abs(random()), -((-64)::tinyint + (-64)::tinyint) from range(2)"
        )
        .unwrap()
        .rows,
        [
            vec![
                Real(-0.747204143391125),
                Real(-0.44176862017860546),
                SmallInt(128)
            ],
            vec![
                Real(-0.6736244023239688),
                Real(-0.329703331670152),
                SmallInt(128)
            ],
        ]
    );
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.18256470778688086)]]
    );
}

#[test]
fn scalar_subqueries_reserve_only_live_projection_streams() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "prepare r as select -(select random());
         select setseed(0.42);
         select exists(select random());
         execute r;
         select random()",
        )
        .unwrap();
    assert_eq!(batch[2].rows, [vec![Bool(true)]]);
    assert_eq!(batch[3].rows, [vec![Real(-0.747204143391125)]]);
    assert_eq!(batch[4].rows, [vec![Real(0.44176862017860546)]]);
}

#[test]
fn exists_prunes_aggregate_streams_before_reserving_draws() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.42)").unwrap();
    db.execute_one("select exists(select count(random()))")
        .unwrap();
    assert_eq!(
        db.execute_one("select sum(random())").unwrap().rows,
        [vec![Real(0.747204143391125)]]
    );
}

#[test]
fn qualify_rejects_volatile_correlated_aliases_before_side_effects() {
    let mut db = Session::default();
    for inner in [
        "select 1 where i=0 and setseed(0.1) is null",
        "select 1 where i=0 and random()>0",
        "select random() where i=0",
        "select 1 where exists(select 1 where i=0 and random()>0)",
    ] {
        db.execute_one("select setseed(0.42)").unwrap();
        let sql = format!(
            "select exists({inner}) e,row_number() over(order by i) r
            from range(2) t(i) qualify not e"
        );
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            "alias e has side effects"
        );
        assert_eq!(
            db.execute_one("select random()").unwrap().rows,
            [[Real(0.747204143391125)]]
        );
    }
}

#[test]
fn correlated_exists_reserves_only_live_predicate_streams() {
    let mut db = Session::default();
    for (condition, next) in [
        ("i=0", 0.747204143391125),
        ("i=0 and random()>0 limit 0", 0.747204143391125),
        ("i=0 and random()>0", 0.44176862017860546),
    ] {
        db.execute_one("select setseed(0.42)").unwrap();
        db.execute_one(&format!(
            "select exists(select random() where {condition}) from range(2) t(i)"
        ))
        .unwrap();
        assert_eq!(
            db.execute_one("select random()").unwrap().rows,
            [[Real(next)]]
        );
    }
    for inner in ["select x", "select 1 where x>0"] {
        let sql = format!(
            "select random() x,row_number() over() r from range(1) qualify exists({inner})"
        );
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            "alias x has side effects"
        );
    }
}

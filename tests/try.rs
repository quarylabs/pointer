use pointer::{Session, Value::*};

#[test]
fn try_is_scoped_to_its_child_and_current_row() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select x, TrY(x::int + 1), try(try(x::int) is null)
         from (values ('1'), ('bad'), ('2147483647'), (null), ('3')) t(x)",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Text("1".into()), Int(2), Bool(false)],
            vec![Text("bad".into()), Null, Bool(true)],
            vec![Text("2147483647".into()), Null, Bool(false)],
            vec![Null, Null, Bool(true)],
            vec![Text("3".into()), Int(4), Bool(false)],
        ]
    );
    for sql in [
        "select try('bad')::int",
        "select try('bad'::int), 2147483647 + 1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn try_handles_checked_operations_and_preserves_type() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select try(abs(-2147483647 - 1)), try(1 // 0), try(1e100::float), try(1 / 2)"
        )
        .unwrap()
        .rows,
        [vec![Null, Null, Null, Real(0.5)]]
    );
    db.execute_one("create table t as select try('bad'::int) as i")
        .unwrap();
    assert!(db.execute_one("insert into t values ('bad')").is_err());
    assert_eq!(
        db.execute_one("select i from t where try(i + 1) is null")
            .unwrap()
            .rows,
        [vec![Null]]
    );
}

#[test]
fn try_does_not_catch_binding_type_syntax_or_limit_errors() {
    let mut db = Session::default();
    for sql in [
        "select try(missing) from range(0)",
        "select try(x) from range(1) a(x), range(1) b(x)",
        "select try(1::unsupported)",
        "select try(unknown_fn(1))",
        "select try(abs(true))",
        "select try('bad'::boolean)",
        "select try(1 and true)",
        "select try()",
        "select try(1, 2)",
        "select try(y) from (values (1, 2)) t(x,y) group by x",
        "select try(x) from range(1000001) t(x)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    let deep = format!("select {}1{}", "try(".repeat(66), ")".repeat(66));
    assert!(db.execute_one(&deep).unwrap_err().contains("depth limit"));
}

#[test]
fn try_composes_with_parameters_window_keys_and_between() {
    let mut db = Session::default();
    let results = db
        .execute(
            "prepare p as select try($1::int between 1 and 3);
        execute p('bad'); execute p('2')",
        )
        .unwrap();
    assert_eq!(results[1].rows, [vec![Null]]);
    assert_eq!(results[2].rows, [vec![Bool(true)]]);
    let ranked = db
        .execute_one(
            "select x, rank() over (order by try(x::int))
        from (values ('2'), ('bad'), ('1')) t(x) order by x",
        )
        .unwrap();
    assert_eq!(ranked.rows[2], [Text("bad".into()), Int(3)]);
    db.execute_one("create table t(i int default try('bad'::int))")
        .unwrap();
    assert_eq!(
        db.execute_one("describe t").unwrap().rows[0][4],
        Text("TRY(CAST('bad' AS INTEGER))".into())
    );
}

#[test]
fn try_preserves_regex_binding_and_recovers_child_casts() {
    let mut db = Session::default();
    assert!(
        db.execute_one("select try(regexp_matches('x', '('))")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select try(regexp_matches('bad'::int::varchar, 'x') or false)")
            .unwrap()
            .rows,
        [vec![Null]]
    );
}

#[test]
fn try_recovers_wide_integer_and_nested_predicate_failures() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select try(case when x::int > 0 then 1 else 2 end),
                try(x::int::varchar like '2'), try(x::bigint + 1), try(x::hugeint)
         from (values ('bad'), ('2'), ('9223372036854775807'), ('1e60')) t(x)",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Null, Null, Null, Null],
            vec![Int(1), Bool(true), BigInt(3), HugeInt(2)],
            vec![Null, Null, Null, HugeInt(i64::MAX.into())],
            vec![Null, Null, Null, Null],
        ]
    );
}

#[test]
fn qualify_evaluates_aliases_inside_try_after_hidden_ranks() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select x::int as n from (values ('bad'), ('2')) t(x)
         qualify row_number() over () > 0 and try(n) is not null",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(2)]]);
    assert!(
        db.execute_one(
            "select x::int as n, row_number() over () as rn from (values ('bad')) t(x)
         qualify try(n) is null"
        )
        .is_err()
    );
}

#[test]
fn try_keeps_in_probes_and_candidates_inside_its_scope() {
    let rows = Session::default()
        .execute_one(
            "select try((100 // b) in (1,3,7,11,13)), try(1 not in (100 // b, 3))
         from (values (0::bigint), (100::bigint)) t(b)",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Null, Null], vec![Bool(true), Bool(false)]]);
}

#[test]
fn try_preserves_narrow_arithmetic_and_scalar_input_types() {
    let rows = Session::default()
        .execute_one(
            "select try(x::tinyint + 1), try(x::smallint + 1),
                try((select 'bad')::int), try(1e100::tinyint)
         from (values (126), (127), (32767)) t(x)",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![TinyInt(127), SmallInt(127), Null, Null],
            vec![Null, SmallInt(128), Null, Null],
            vec![Null, Null, Null, Null],
        ]
    );
}

#[test]
fn qualify_can_fold_a_negated_constant_alias_before_ranking() {
    let rows = Session::default()
        .execute_one("select 1 as n qualify row_number() over () = 1 and try(-n) = -1")
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(1)]]);
}

#[test]
fn try_rejects_volatile_children_without_consuming_streams() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.42)").unwrap();
    for sql in [
        "select try(random())",
        "select try(coalesce(1, random()))",
        "select try(setseed(0))",
        "select try((select random()))",
        "select try((select (select random())))",
        "select try((select count(setseed(0))))",
        "select try((select max(random())))",
        "select try((select arg_max(1, random())))",
        "select try((select first(1 order by random())))",
        "select try((select first(1) filter(where random()>0)))",
    ] {
        assert!(
            db.execute_one(sql).unwrap_err().contains("volatile"),
            "{sql}"
        );
    }
    for sql in [
        "select try(exists(select setseed(0)))",
        "select try(1 in (select random()))",
        "select try(1 in (select 1))",
    ] {
        assert!(
            db.execute_one(sql).unwrap_err().contains("EXISTS/IN"),
            "{sql}"
        );
    }
    assert_eq!(
        db.execute_one("select random(), try('bad'::int)")
            .unwrap()
            .rows,
        [vec![Real(0.747204143391125), Null]]
    );
    assert_eq!(
        db.execute_one("select try((values(random()))) >= 0, try((select 1 where random() >= 0))")
            .unwrap()
            .rows,
        [vec![Bool(true), Int(1)]]
    );
}

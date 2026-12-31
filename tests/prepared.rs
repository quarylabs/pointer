use pointer::{Session, Value::*};

#[test]
fn distinct_inference_preserves_operand_order_and_integer_literal_width() {
    for (expr, integer, small) in [
        ("$1 is distinct from $1::int", 1, 7),
        ("$1::int is distinct from $1", 7, 7),
        ("? is distinct from (1::smallint + 1)", 7, 1),
        ("(1 + 1::smallint) is distinct from ?", 7, 1),
        ("? is distinct from (1::smallint + 1::int)", 1, 7),
        ("? is distinct from (1::smallint + 40000)", 1, 7),
    ] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table flags(b bool); set variable x=1;
             prepare p as insert into flags values ({expr}) returning getvariable('x');
             set variable x=7"
        ))
        .unwrap();
        for (arg, expected) in [("2", integer), ("2::smallint", small)] {
            assert_eq!(
                db.execute_one(&format!("execute p({arg})")).unwrap().rows,
                [[Int(expected)]],
                "{expr}: {arg}"
            );
        }
    }
}

#[test]
fn prepared_insert_infers_is_predicate_arguments() {
    let mut db = Session::default();
    db.execute(
        "create table flags(b bool); set variable x=1;
         prepare p as insert into flags values (? is true) returning b,getvariable('x');
         prepare q as insert into flags values (1 is not distinct from ?) returning b,getvariable('x');
         set variable x=7",
    ).unwrap();
    for (call, x) in [
        ("p(true)", 1),
        ("p(1)", 7),
        ("q(1::bigint)", 7),
        ("q(1)", 1),
    ] {
        assert_eq!(
            db.execute_one(&format!("execute {call}")).unwrap().rows,
            [[Bool(true), Int(x)]],
            "{call}"
        );
    }
}

#[test]
fn empty_membership_inputs_still_check_supplied_argument_types() {
    for input in ["select ?", "values (?)"] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table flags(b bool);
             prepare p as insert into flags select true in
                 (select 1::double in ({input}) limit 0) returning b"
        ))
        .unwrap();
        assert!(db.execute_one("execute p(true)").is_err(), "{input}");
        assert!(
            db.execute_one("select * from flags")
                .unwrap()
                .rows
                .is_empty()
        );
        assert_eq!(
            db.execute_one("execute p(2)").unwrap().rows,
            [[Bool(false)]]
        );
    }
}

#[test]
fn prepared_insert_binds_subqueries_in_the_source_cte_scope() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int);
         prepare p as insert into t with a as (select 42 as i)
             select (select i from a) returning i",
    )
    .unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Int(42)]]);
    db.execute(
        "create table flags(b bool);
         prepare q as insert into flags with a as
             (select 1::double in (values (1), (?) union all select true) as b)
             select b from a returning b",
    )
    .unwrap();
    assert_eq!(db.execute_one("execute q(2)").unwrap().rows, [[Bool(true)]]);
}

#[test]
fn prepared_insert_rebinds_settings_read_by_the_source() {
    let mut db = Session::default();
    db.execute(
        "create table flags(b bool); set integer_division=true; set variable x=1;
         prepare p as insert into flags values(current_setting('integer_division')) returning 1;
         prepare q as insert into flags select current_setting('integer_division')
            returning b,current_setting('integer_division'),getvariable('x');
         reset integer_division; set variable x=7; execute p",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select b from flags").unwrap().rows,
        [[Bool(false)]]
    );
    assert_eq!(
        db.execute_one("execute q").unwrap().rows,
        [[Bool(false), Bool(false), Int(7)]]
    );
}

#[test]
fn prepared_insert_keeps_operators_but_rebinds_settings_on_type_changes() {
    let mut db = Session::default();
    db.execute(
        "create table t(i double); create table flags(b bool); set variable x=1; set integer_division=true;
         prepare p as insert into t values(nullif(3/2,$1))
             returning i,3/2,current_setting('integer_division'),getvariable('x');
         prepare q as insert into t values(nullif(fdiv(3,2),$1))
             returning i,3/2,current_setting('integer_division'),getvariable('x');
         prepare r as insert into flags values(3/2 in (1,2)) returning b, current_setting('integer_division');
         set variable x=7; reset integer_division",
    ).unwrap();
    for (call, cached) in [
        ("execute p(3)", true),
        ("execute p(3::double)", false),
        ("execute q(3)", false),
        ("execute q(3::double)", true),
    ] {
        assert_eq!(
            db.execute_one(call).unwrap().rows,
            [[
                Real(1.0),
                Int(1),
                Bool(cached),
                Int(if cached { 1 } else { 7 })
            ]],
            "{call}"
        );
    }
    assert_eq!(
        db.execute_one("execute r").unwrap().rows,
        [[Bool(true), Bool(true)]]
    );
}

#[test]
fn prepared_insert_reuses_bindings_but_not_random_values() {
    let mut db = Session::default();
    db.execute(
        "create table t(i double); set variable x=1; select setseed(0.42);
         prepare p as insert into t values(random()) returning i,random(),getvariable('x');
         prepare s as insert into t values(setseed(?)) returning getvariable('x');
         set variable x=7",
    )
    .unwrap();
    for (source, result) in [
        (0.747204143391125, 0.44176862017860546),
        (0.18256470778688086, 0.7935885720545943),
    ] {
        assert_eq!(
            db.execute_one("execute p").unwrap().rows,
            [[Real(source), Real(result), Int(1)]]
        );
    }
    assert_eq!(
        db.execute_one("execute s(0::double)").unwrap().rows,
        [[Int(1)]]
    );
    assert_eq!(db.execute_one("execute s(0.0)").unwrap().rows, [[Int(7)]]);
}

#[test]
fn insert_values_wrappers_are_not_target_columns() {
    let mut db = Session::default();
    db.execute(
        r#"create table t("values" int, b int);
           insert into t (values) values (1);
           insert into t as dst ("values", b) (values (2, 3));
           insert into t (values, b) values (4, 5);
           prepare p as insert into t ((values ($1, $2), ($2, $1)));
           execute p(6, 7)"#,
    )
    .unwrap();
    for sql in [
        "insert into t (values (8, 9)",
        "insert into t (values,) values (8, 9)",
        "insert into t (values (8, 9)) values (10, 11)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select * from t order by 1").unwrap().rows,
        [
            vec![Int(1), Null],
            vec![Int(2), Int(3)],
            vec![Int(4), Int(5)],
            vec![Int(6), Int(7)],
            vec![Int(7), Int(6)],
        ]
    );
}

#[test]
fn insert_values_wrappers_respect_query_depth() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    let insert = |n| format!("insert into t {}values (1){}", "(".repeat(n), ")".repeat(n));
    db.execute_one(&insert(24)).unwrap();
    assert!(db.execute_one(&insert(25)).is_err());
}

#[test]
fn values_are_typed_and_not_reparsed() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "prepare p as select $2, $1, $2, $2 is null, '$1 ?';
         execute P(true, 'x''); deallocate p; --');
         execute p(1 + 2, null);
         execute p(null, 3::double)",
        )
        .unwrap();
    let text = Text("x'); deallocate p; --".into());
    let literal = Text("$1 ?".into());
    assert_eq!(
        batch[1].rows,
        [vec![
            text.clone(),
            Bool(true),
            text,
            Bool(false),
            literal.clone()
        ]]
    );
    assert_eq!(
        batch[2].rows,
        [vec![Null, Int(3), Null, Bool(true), literal.clone()]]
    );
    assert_eq!(
        batch[3].rows,
        [vec![Real(3.), Null, Real(3.), Bool(false), literal]]
    );
}

#[test]
fn bindings_and_failed_executions_are_isolated() {
    let mut db = Session::default();
    db.execute("prepare q as select ?2::int, ?1; prepare n as select $a + $b, $A")
        .unwrap();
    for sql in [
        "execute q",
        "execute q(1)",
        "execute q(1,2,3)",
        "execute q(1,'bad')",
        "execute q(i,2)",
        "execute n(a := 2, a := 3)",
        "execute n(2,b := 3)",
        "prepare q as select $0",
        "prepare q as select ?, $name",
        "prepare q as select $1 +",
        "prepare q as execute q",
        "select $1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("execute q(null,'42')").unwrap().rows,
        [vec![Int(42), Null]]
    );
    assert_eq!(
        db.execute_one("execute n(B := 4,a := 3)").unwrap().rows,
        [vec![Int(7), Int(3)]]
    );
}

#[test]
fn shared_catalog_but_private_statement_names() {
    let mut db = Session::default();
    let mut other = db.connect();
    db.execute("create table t(i int); prepare p as select * from t")
        .unwrap();
    assert!(other.execute_one("execute p").is_err());
    other
        .execute("prepare p as insert into t values (?); execute p(7)")
        .unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(7)]]);
    db.execute("deallocate prepare P; deallocate p").unwrap();
    assert!(db.execute_one("execute p").is_err());
    other.execute_one("execute p(8)").unwrap();
    db.execute_one("drop table t").unwrap();
    assert!(other.execute_one("execute p(9)").is_err());
}

#[test]
fn mutations_use_the_active_transaction() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1),(2);
        prepare u as update t set i=? where i=?;
        prepare d as delete from t where i=$1;
        begin; execute d(1); rollback;
        execute u(null,2); execute d(null)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by i").unwrap().rows,
        [vec![Int(1)], vec![Null]]
    );
    db.execute("begin; execute d(1)").unwrap();
    assert!(db.execute_one("execute u(7)").is_err());
    assert!(db.execute_one("deallocate d").is_err());
    db.execute("commit; execute d(2)").unwrap();
    assert_eq!(db.execute_one("select * from t").unwrap().rows.len(), 2);
}

#[test]
fn settings_are_fresh_for_both_arguments_and_body() {
    let mut db = Session::default();
    let out = db
        .execute(
            "prepare p as select current_setting('threads'), $1;
        set threads=1; execute p(current_setting('threads'));
        set threads=2; execute p(current_setting('threads'))",
        )
        .unwrap();
    assert_eq!(out[2].rows, [vec![Int(1), Int(1)]]);
    assert_eq!(out[4].rows, [vec![Int(2), Int(2)]]);
}

#[test]
fn replacement_resets_slots_and_batches_validate_before_execution() {
    let mut db = Session::default();
    db.execute_one("prepare p as select $2").unwrap();
    assert!(db.execute_one("execute p(1)").is_err());
    assert!(db.execute_one("execute p(1,2)").is_err());
    db.execute_one("prepare p as values ($1), ($1)").unwrap();
    assert!(db.execute_one("deallocate p; select 1").is_err());
    assert_eq!(
        db.execute_one("execute p(null::int)").unwrap().rows,
        [vec![Null], vec![Null]]
    );
    db.execute_one("prepare p as select 42").unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(42)]]);
}

#[test]
fn anonymous_positions_follow_the_highest_explicit_position() {
    let mut db = Session::default();
    db.execute_one("prepare p as values ($2, ?, $1, ?2, ?)")
        .unwrap();
    assert!(db.execute_one("execute p(1, 2)").is_err());
    assert_eq!(
        db.execute_one("execute p(1, 2, 3, 4)").unwrap().rows,
        [vec![Int(2), Int(3), Int(1), Int(2), Int(4)]]
    );
    assert!(
        db.execute_one(&format!("prepare q as select ${}, ?", usize::MAX))
            .is_err()
    );
}

#[test]
fn invalid_insert_destinations_do_not_replace_a_prepared_statement() {
    let mut db = Session::default();
    db.execute("create table t(i int, j int default 12); prepare p as insert into t(i) values (?)")
        .unwrap();
    for (sql, error) in [
        (
            "prepare p as insert into t(missing) values (?)",
            "unknown column missing",
        ),
        (
            "prepare p as insert into t(i, I) values (?, ?)",
            "duplicate column i",
        ),
        (
            "prepare p as insert into t(j, missing) select ?, 1",
            "unknown column missing",
        ),
        (
            "prepare p as insert into t(missing) values (?) returning i",
            "unknown column missing",
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap_err(), error, "{sql}");
    }
    db.execute("execute p(10); prepare p as insert into t(j) values (?); execute p(70)")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by j").unwrap().rows,
        [vec![Int(10), Int(12)], vec![Null, Int(70)]]
    );
}

#[test]
fn invalid_insert_targets_preserve_the_original_returning_binding() {
    for body in [
        "t(i,j) values (?)",
        "t(i) values (?,?)",
        "t values (?)",
        "t(i) values (?), (?,?)",
        "t(i) select 1, ?::int",
        "t(i,j) select $1::int + $1::int",
        "t(i,j) select nullif(2,?)",
        "t(i,j) select ? in (select 1)",
        "t(i) values (random() + missing)",
        "t(i) values (current_setting('threads') + missing)",
        "t(i) values (case when current_setting('integer_division') then missing else 1 end)",
        "t(i,j) select (select 1) where ?::boolean",
        "t(i,j) select 1 where ? is true",
        "t(i,j) select (select ? is true)",
        "t(i,j) select 1 where ? is not false",
        "t(i,j) select (select ?::int)",
        "t(i,j) select ?=1",
        "t(i) values (?) on conflict do nothing",
        "t(i) values (?) on conflict (i) do nothing",
        "missing values (?)",
    ] {
        let mut db = Session::default();
        db.execute(
            "create table t(i int, j int default 12); set variable x=1;
             prepare p as insert into t(i) values (?) returning getvariable('x')::bigint;
             set variable x=2",
        )
        .unwrap();
        assert!(
            db.execute_one(&format!("prepare p as insert into {body}"))
                .is_err(),
            "{body}"
        );
        assert_eq!(
            db.execute_one("execute p(3)").unwrap().rows,
            [[BigInt(1)]],
            "{body}"
        );
        assert_eq!(db.execute_one("from t").unwrap().rows, [[Int(3), Int(12)]]);
    }
}

#[test]
fn constant_values_cast_before_replacement_but_do_not_write_rows() {
    let mut db = Session::default();
    db.execute(
        "create table t(j varchar, i int);
                prepare p as insert into t(i) values (?) returning i + 100",
    )
    .unwrap();
    for values in [
        "('bad')",
        "('bad'::int)",
        "('bad'::int+1)",
        "('bad'::int in (1,2))",
        "(1), ('bad')",
        "('bad') returning current_setting('threads')",
        "('bad') returning current_setting('integer_division')",
    ] {
        let sql = format!("prepare p as insert into t(i) values {values}");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
    assert!(db.execute_one("from t").unwrap().rows.is_empty());
    assert_eq!(db.execute_one("execute p(3)").unwrap().rows, [[Int(103)]]);
    db.execute(
        "prepare p as insert into t(i) values
                (case when true then 1 else 'bad'::int end), (coalesce(2,'bad'::int))",
    )
    .unwrap();
    assert_eq!(db.execute_one("from t").unwrap().rows, [[Null, Int(3)]]);
    db.execute_one("execute p").unwrap();
    assert_eq!(
        db.execute_one("select i from t order by i").unwrap().rows,
        [[Int(1)], [Int(2)], [Int(3)]]
    );
}

#[test]
fn division_setting_does_not_defer_values_width_validation() {
    let mut db = Session::default();
    db.execute("create table t(b bool); prepare p as insert into t values(true) returning b")
        .unwrap();
    assert_eq!(
        db.execute_one(
            "prepare p as insert into t values(current_setting('integer_division'),?) returning b",
        )
        .unwrap_err(),
        "wrong insert width"
    );
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Bool(true)]]);

    db.execute("create table flags(b bool); prepare p as select ?")
        .unwrap();
    assert_eq!(
        db.execute_one(
            "prepare p as insert into flags values (current_setting('integer_division'), ?)
             returning b, current_setting('integer_division')",
        )
        .unwrap_err(),
        "wrong insert width"
    );
    assert_eq!(db.execute_one("execute p(42)").unwrap().rows, [[Int(42)]]);
}

#[test]
fn insert_values_read_division_setting_at_execute() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int);
         set integer_division=false;
         prepare p as insert into t values
             (case when current_setting('integer_division') then 1 else 'bad'::int end);
         set integer_division=true;
         execute p",
    )
    .unwrap();
    assert_eq!(db.execute_one("from t").unwrap().rows, [[Int(1)]]);
}

#[test]
fn deferred_insert_casts_fail_only_at_execute() {
    let mut db = Session::default();
    db.execute_one("create table t(i int primary key)").unwrap();
    for (source, execute) in [
        ("select 'bad'::int", "execute p"),
        ("values ('bad'::int in (select 1))", "execute p"),
        ("values ('bad'::int),($1)", "execute p(1)"),
        ("values (random() + 'bad'::int)", "execute p"),
        ("values ('bad'::int), (random())", "execute p"),
        ("values (setseed(2))", "execute p"),
        ("values ('bad') on conflict do nothing", "execute p"),
        (
            "values (current_setting('threads') + 'bad'::int)",
            "execute p",
        ),
        ("values (?) returning 'bad'::int", "execute p(1)"),
    ] {
        db.execute_one(&format!("prepare p as insert into t {source}"))
            .unwrap();
        assert!(db.execute_one(execute).is_err(), "{source}");
        assert!(db.execute_one("from t").unwrap().rows.is_empty());
    }
}

#[test]
fn prepared_width_errors_do_not_discard_prior_statements() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    for values in ["(?, ?)", "(?), (?, ?)"] {
        let sql = format!("insert into t values (1); prepare p as insert into t values {values}");
        assert!(db.execute(&sql).is_err());
    }
    assert_eq!(db.execute_one("from t").unwrap().rows, [[Int(1)], [Int(1)]]);
}

#[test]
fn unresolved_select_width_and_returning_conversion_wait_for_execute() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int, j int);
                prepare p as insert into t select ?;
                prepare q as insert into t(i) values (?) returning 'bad'::int",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("execute p(3)").unwrap_err(),
        "wrong insert width"
    );
    assert!(db.execute_one("execute q(3)").is_err());
    for expr in [
        "? + 1",
        "nullif(?, 2)",
        "? is null",
        "(select ?)",
        "(select ? is null)",
    ] {
        db.execute_one(&format!("prepare p as insert into t select {expr}"))
            .unwrap();
        assert_eq!(
            db.execute_one("execute p(3)").unwrap_err(),
            "wrong insert width"
        );
    }
    assert!(db.execute_one("from t").unwrap().rows.is_empty());
    db.execute("prepare p as insert into t(i) select ?; execute p(3)")
        .unwrap();
    assert_eq!(db.execute_one("from t").unwrap().rows, [[Int(3), Null]]);
}

#[test]
fn prepared_conflict_targets_require_a_matching_key() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int primary key, j int unique, k int not null);
                prepare p as insert into t values (?,2,3) on conflict do nothing",
    )
    .unwrap();
    for clause in [
        "(k) do nothing",
        "(missing) do nothing",
        "do update set k=4",
    ] {
        let sql = format!("prepare p as insert into t values (?,2,3) on conflict {clause}");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
    db.execute(
        "execute p(1); execute p(2);
                prepare p as insert into t values (?,4,5) on conflict(i,i) do nothing;
                execute p(1)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("from t").unwrap().rows,
        [[Int(1), Int(2), Int(3)]]
    );
}

#[test]
fn insert_destinations_use_the_visible_schema_without_freezing_slots_or_source() {
    let mut db = Session::default();
    db.execute(
        "begin; create table t(i int, j int);
         prepare p as insert into t(j) values (getvariable($key));
         rollback; create table t(j int, i int);
         set variable x = 42; execute p(key := 'x')",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(42), Null]]
    );
}

#[test]
fn insert_returning_binds_before_registration_without_running_the_insert() {
    let mut db = Session::default();
    db.execute(
        "begin; create table t(i integer primary key);
         prepare p as insert into t as a select ? returning t.i, t.*, '?', i+1",
    )
    .unwrap();
    assert!(db.execute_one("from t").unwrap().rows.is_empty());
    db.execute_one("commit").unwrap();

    for expr in [
        "a.i",
        "a.*",
        "missing",
        "getvariable(missing)",
        "getvariable(12)",
        "case when true then i else a.i end",
    ] {
        let sql = format!("prepare p as insert into t as a values (1) returning {expr}");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("execute p(3)").unwrap().rows,
        [[Int(3), Int(3), Text("?".into()), Int(4)]]
    );

    db.execute_one("prepare b as insert into t values (5) returning 'bad'::integer")
        .unwrap();
    assert!(db.execute_one("execute b").is_err());
    assert_eq!(db.execute_one("from t").unwrap().rows, [[Int(3)]]);
}

#[test]
fn insert_returning_rejects_even_nested_and_reused_parameters_at_prepare() {
    let mut db = Session::default();
    db.execute_one("create table t(i integer)").unwrap();
    for expr in [
        "?",
        "i / ?",
        "? / i",
        "i, ?::integer",
        "nullif(i, ?)",
        "coalesce(i, ?)",
        "case when true then i else ? end",
        "case when ? then i else 0 end",
        "getvariable(?)",
        "$1",
        "$x",
    ] {
        let sql = format!("prepare bad as insert into t values (1) returning {expr}");
        let err = db.execute_one(&sql).unwrap_err();
        assert!(
            err.contains("Unexpected prepared parameter"),
            "{sql}: {err}"
        );
    }
    for slot in ["$1", "$x"] {
        let sql = format!("prepare bad as insert into t values ({slot}) returning i + {slot}");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
    assert!(db.execute_one("execute bad(x := 1)").is_err());
    assert!(db.execute_one("from t").unwrap().rows.is_empty());
}

#[test]
fn insert_returning_uses_the_alias_only_with_on_conflict() {
    let mut db = Session::default();
    db.execute_one("create table t(i integer primary key)")
        .unwrap();
    assert!(
        db.execute_one("insert into t as a values (1) returning a.i")
            .is_err()
    );
    assert_eq!(
        db.execute_one("insert into t as a values (1) returning t.i")
            .unwrap()
            .rows,
        [[Int(1)]]
    );
    let sql = "prepare p as insert into t as a values (?) on conflict do nothing returning";
    assert!(db.execute_one(&format!("{sql} t.i")).is_err());
    db.execute_one(&format!("{sql} a.*")).unwrap();
    assert!(db.execute_one("execute p(1)").unwrap().rows.is_empty());
    assert_eq!(db.execute_one("execute p(2)").unwrap().rows, [[Int(2)]]);
}

#[test]
fn insert_returning_uses_fresh_variable_values_at_execute() {
    let mut db = Session::default();
    db.execute(
        "create table t(i integer);
         prepare p as insert into t values (getvariable($x)) returning coalesce(i, getvariable('fallback'));
         set variable fallback = 7",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("execute p(x := 'absent')").unwrap().rows,
        [[Int(7)]]
    );
}

#[test]
fn insert_returning_keeps_bound_lookups_until_a_rebind_is_needed() {
    let mut db = Session::default();
    db.execute(
        "create table t(i integer);
         prepare p as insert into t(i) values (?) returning getvariable('fallback');
         prepare c as insert into t values (1) returning getvariable('fallback');
         set variable fallback=7",
    )
    .unwrap();
    assert_eq!(db.execute_one("execute p(3)").unwrap().rows, [[Null]]);
    assert_eq!(db.execute_one("execute c").unwrap().rows, [[Null]]);
    assert_eq!(
        db.execute_one("execute p(4::bigint)").unwrap().rows,
        [[Int(7)]]
    );
    assert_eq!(db.execute_one("execute p(5)").unwrap().rows, [[Null]]);

    db.execute(
        "prepare c as insert into t values (1) returning getvariable('fallback');
                set variable fallback=8",
    )
    .unwrap();
    assert!(
        db.execute_one("prepare c as insert into t values (1) returning getvariable(missing)")
            .is_err()
    );
    assert_eq!(db.execute_one("execute c").unwrap().rows, [[Int(7)]]);
    db.execute_one("alter table t add column j integer")
        .unwrap();
    assert_eq!(db.execute_one("execute p(6)").unwrap().rows, [[Int(8)]]);
}

#[test]
fn insert_returning_rebinds_for_unresolved_select_and_conflict() {
    let mut db = Session::default();
    db.execute(
        "create table t(i integer primary key);
         prepare s as insert into t select ? returning getvariable('x');
         prepare c as insert into t values (?) on conflict do nothing returning getvariable('x');
         set variable x=7",
    )
    .unwrap();
    assert_eq!(db.execute_one("execute s(1)").unwrap().rows, [[Int(7)]]);
    assert_eq!(db.execute_one("execute c(2)").unwrap().rows, [[Int(7)]]);
}

#[test]
fn returning_rebinds_for_table_scans_but_not_constant_sources() {
    let mut db = Session::default();
    db.execute(
        "create table t(i integer); create table u(i integer); insert into u values (1);
         prepare p as insert into t select i from u returning getvariable('x');
         prepare q as insert into t select i from range(1) cross join (select i from u) d returning getvariable('x');
         prepare r as insert into t select 1 from range(1) returning getvariable('x');
         set variable x=7",
    ).unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Int(7)]]);
    assert_eq!(db.execute_one("execute q").unwrap().rows, [[Int(7)]]);
    assert_eq!(db.execute_one("execute r").unwrap().rows, [[Null]]);
}

#[test]
fn nested_parameter_casts_determine_the_bound_source_type() {
    let mut db = Session::default();
    db.execute(
        "create table t(i integer);
         prepare a as insert into t values (?::integer+1) returning getvariable('x');
         prepare b as insert into t select case when true then abs(?::integer) else 0 end returning getvariable('x');
         prepare c as insert into t values ((?+1)::integer) returning getvariable('x');
         set variable x=7",
    ).unwrap();
    assert_eq!(db.execute_one("execute a(3)").unwrap().rows, [[Null]]);
    assert_eq!(db.execute_one("execute b(3)").unwrap().rows, [[Null]]);
    assert_eq!(db.execute_one("execute c(3)").unwrap().rows, [[Int(7)]]);
}

#[test]
fn repeated_source_parameters_force_returning_to_rebind() {
    let mut db = Session::default();
    db.execute(
        "create table t(i integer);
         prepare a as insert into t values ($1::int + $1) returning getvariable('x');
         prepare b as insert into t values ($1::int + $1::int) returning getvariable('x');
         prepare c as insert into t values (nullif(?::int,2)) returning getvariable('x');
         prepare d as insert into t values (nullif(2,?::int)) returning getvariable('x');
         set variable x=7",
    )
    .unwrap();
    for sql in ["execute a(3)", "execute b(3)", "execute c(3)"] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [[Int(7)]]);
    }
    assert_eq!(db.execute_one("execute d(3)").unwrap().rows, [[Null]]);
}

#[test]
fn nullif_reuses_returning_only_for_matching_literal_types() {
    for (left, matching, different) in [
        ("1.0", "3.0", "3::double"),
        ("-1.0", "3.0", "30.0"),
        ("1.00", "3.00", "3.0"),
        ("(select 1.0)", "3.0", "3::double"),
        ("(select 1.00)", "3.00", "3.0"),
        ("(select 1::double)", "3::double", "3.0"),
        ("1.0::double", "3::double", "3.0"),
        ("1.0::double", "3e0", "3.0 + 2"),
        ("1.0", "3.0", "3.0 + NULL"),
        ("1::double", "3::double + NULL", "3.0 + NULL"),
        ("1::double", "NULL + 3::double", "NULL + 3.0"),
        ("1::double", "3e0 * NULL", "3.0 * NULL"),
        ("1::double", "(4 / 2) + 1.0", "((4 // 2) + NULL) + 1.0"),
        (
            "1::double",
            "(3::double + NULL) + 2",
            "(3::float + NULL) + 2",
        ),
        ("1::float", "(3::float + NULL) + 2", "3::float + 2::double"),
        ("1.0 + 2", "((4 // 2) + NULL) + 1.0", "(4 / 2) + 1.0"),
        ("1.0 + 2::tinyint", "1234.0", "123456.0"),
        ("1.0 + 2::smallint", "123456.0", "1234.0"),
        ("1e0", "3::double", "3.0"),
    ] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(i double);
             prepare p as insert into t values (nullif({left}, $1)) returning getvariable('x');
             set variable x=7"
        ))
        .unwrap();
        for (arg, expected) in [(different, Int(7)), (matching, Null)] {
            assert_eq!(
                db.execute_one(&format!("execute p({arg})")).unwrap().rows,
                [[expected]],
                "{left}, {arg}"
            );
        }
    }
}

#[test]
fn returning_matches_decimal_arithmetic_and_branch_types() {
    for (target, source, matching, different) in [
        ("double", "nullif(1.0+2.0, $1)", "30.0", "3.0"),
        (
            "double",
            "nullif(1.0+2::double, $1)",
            "3.0+2::double",
            "3.0",
        ),
        ("double", "nullif(1.0*2.0, $1)", "30.00", "3.00"),
        ("double", "coalesce($1,1.0)", "3.0", "3::double"),
        (
            "double",
            "coalesce($1,case when true then 1.0 else setseed(0) end)",
            "3.0",
            "3::double",
        ),
        (
            "double",
            "coalesce($1,case when false then setseed(0) else 1.0 end)",
            "3.0",
            "3.00",
        ),
        (
            "double",
            "coalesce($1,case when true then 1.0 else random() end)",
            "3::double",
            "3.0",
        ),
        (
            "double",
            "case when true then $1 else 1.0 end",
            "3.0",
            "3.00",
        ),
        ("bool", "$1 in (1.0,2.0)", "3.0", "3::double"),
        ("bool", "$1 in [1.0,2.0]", "3.0", "30.0"),
        ("bool", "1.0 in [$1,2]", "3", "3000000000.0"),
        ("bool", "1.0 in [$1,2.00]", "3.00", "3.0"),
    ] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(i {target});
             prepare p as insert into t values ({source}) returning getvariable('x');
             set variable x=7"
        ))
        .unwrap();
        for (arg, expected) in [(matching, Null), (different, Int(7))] {
            assert_eq!(
                db.execute_one(&format!("execute p({arg})")).unwrap().rows,
                [[expected]],
                "{source}, {arg}"
            );
        }
    }
}

#[test]
fn named_decimal_arguments_preserve_precision_across_queries_and_conditionals() {
    for (arg, first) in [
        ("(select 3.0)", Int(1)),
        ("(select 3.0 from range(1))", Int(1)),
        ("(select -3.0)", Int(1)),
        ("case when true then 3.0 else 2.0 end", Int(1)),
        ("coalesce(3.0,2.0)", Int(1)),
        ("(select 3.00)", Int(7)),
        ("(select 30.0)", Int(7)),
        ("(select 3::double)", Int(7)),
        ("case when true then 3.0 else 2.00 end", Int(7)),
        ("coalesce(3.0,20.0)", Int(7)),
    ] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(i double);
             set variable x=1;
             set variable arg={arg};
             prepare p as insert into t values (nullif(1.0,$arg)) returning getvariable('x');
             set variable x=7"
        ))
        .unwrap();
        assert_eq!(
            db.execute_one("execute p").unwrap().rows,
            [[first]],
            "{arg}"
        );
        db.execute_one("set variable arg=3.0").unwrap();
        assert_eq!(
            db.execute_one("execute p").unwrap().rows,
            [[Int(1)]],
            "{arg}"
        );
    }
}

#[test]
fn direct_decimal_conditionals_match_named_and_positional_parameters() {
    let mut db = Session::default();
    db.execute(
        "create table t(i double);
        set variable x=1;
        prepare p as insert into t values (nullif(1.0,$arg)) returning getvariable('x');
        prepare q as insert into t values (nullif(1.0,$1)) returning getvariable('x');
        set variable x=7",
    )
    .unwrap();
    for (arg, expected) in [
        ("case when true then 3.0 else 2.0 end", Int(1)),
        ("coalesce(3.0,2.0)", Int(1)),
        ("case when true then 3.0 else 2.00 end", Int(7)),
        ("coalesce(3.0,20.0)", Int(7)),
    ] {
        for call in [
            format!("execute p(arg := {arg})"),
            format!("execute q({arg})"),
        ] {
            assert_eq!(
                db.execute_one(&call).unwrap().rows,
                [[expected.clone()]],
                "{call}"
            );
        }
    }
}

#[test]
fn returning_matches_named_decimal_variables_after_reassignment() {
    let mut db = Session::default();
    db.execute(
        "create table t(i double);
        set variable arg=3.0;
        prepare p as insert into t values (nullif(1.0,$arg)) returning getvariable('x');
        prepare q as insert into t values (nullif(1::double,$arg)) returning getvariable('x');
        set variable x=7",
    )
    .unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Null]]);
    for (arg, expected) in [
        ("3::double", Int(7)),
        ("30.0", Int(7)),
        ("4.0", Null),
        ("(select 3.0)", Null),
        ("(values (30.0))", Int(7)),
    ] {
        db.execute_one(&format!("set variable arg={arg}")).unwrap();
        assert_eq!(db.execute_one("execute p").unwrap().rows, [[expected]]);
        let expected = if arg == "3::double" { Null } else { Int(7) };
        assert_eq!(db.execute_one("execute q").unwrap().rows, [[expected]]);
    }
}

#[test]
fn conditional_source_parameters_bind_in_expression_order() {
    for (source, integer, bigint) in [
        ("case when true then $1 else $1::int end", Null, Int(7)),
        ("case when true then $1::int else $1 end", Int(7), Int(7)),
        (
            "case when true then $1::int else $1::int end",
            Int(7),
            Int(7),
        ),
        ("case when true then $1 else 3 end", Null, Int(7)),
        ("case when false then $1 else $1::bigint end", Int(7), Null),
        ("nullif(2,$1)", Null, Int(7)),
        ("nullif(2::bigint,$1)", Int(7), Null),
        ("nullif($1,2)", Int(7), Int(7)),
        ("coalesce($1,$1::int)", Null, Int(7)),
        ("coalesce($1::int,$1)", Int(7), Int(7)),
        ("case when true then $1 else null end", Int(7), Int(7)),
        ("case when true then $1 else $1::int+1 end", Null, Int(7)),
        (
            "case when true then $1 when false then $1 else 3 end",
            Null,
            Int(7),
        ),
    ] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(i int);
            prepare p as insert into t values ({source}) returning getvariable('x');
            set variable x=7"
        ))
        .unwrap();
        assert_eq!(
            db.execute_one("execute p(3)").unwrap().rows,
            [[integer]],
            "{source}"
        );
        assert_eq!(
            db.execute_one("execute p(3::bigint)").unwrap().rows,
            [[bigint]],
            "{source}"
        );
    }

    let mut db = Session::default();
    db.execute("create table t(i int);
        prepare p as insert into t values (case when $1 then 1 else 2 end) returning getvariable('x');
        set variable x=7").unwrap();
    assert_eq!(db.execute_one("execute p(true)").unwrap().rows, [[Null]]);
}

#[test]
fn returning_rebinds_when_a_source_parameter_is_also_in_the_filter() {
    for (filter, expected) in [("$1 > 0", Int(7)), ("$1::int > 0", Int(7)), ("true", Null)] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(i int);
            prepare p as insert into t select case when true then $1 else 3 end
                where {filter} returning getvariable('x');
            set variable x=7"
        ))
        .unwrap();
        assert_eq!(
            db.execute_one("execute p(3)").unwrap().rows,
            [[expected]],
            "{filter}"
        );
    }
}

#[test]
fn membership_union_defers_only_untyped_input_comparisons() {
    let mut db = Session::default();
    db.execute_one("create table t(b bool)").unwrap();
    let prepare = |input: &str| {
        format!(
            "prepare p as insert into t select 1::double in ({input} union all select true) returning b"
        )
    };
    for input in [
        "values (?), (1)",
        "values (1), (?)",
        "values (?)",
        "select ?",
    ] {
        db.execute_one(&prepare(input)).unwrap();
        assert_eq!(db.execute_one("execute p(3)").unwrap().rows, [[Bool(true)]]);
    }
    for input in ["values (NULL)", "values (?::bool)", "values (?, 1)"] {
        assert!(db.execute_one(&prepare(input)).is_err());
    }
}

#[test]
fn direct_and_derived_values_replace_statements_at_different_times() {
    let mut db = Session::default();
    db.execute("create table t(i int,b bool); prepare p as select ?")
        .unwrap();
    assert_eq!(
        db.execute_one("prepare p as insert into t values ('bad',1 in (1)),(2,true) returning i")
            .unwrap_err(),
        "invalid numeric cast"
    );
    assert_eq!(db.execute_one("execute p(42)").unwrap().rows, [[Int(42)]]);

    db.execute_one(
        "prepare p as insert into t select x, x in (1)
         from (values (?), ('bad'), (2)) v(x) returning i",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("execute p(3)").unwrap_err(),
        "invalid numeric cast"
    );
    assert!(db.execute_one("from t").unwrap().rows.is_empty());
}

#[test]
fn membership_values_use_insert_and_derived_column_types() {
    let mut db = Session::default();
    db.execute("create table t(i int,b bool);
        prepare p as insert into t values ('1',1 in (1)),(2,true) returning i;
        prepare q as insert into t select x, x in (1) from (values (?), ('1'), (2)) v(x) returning i").unwrap();
    assert_eq!(
        db.execute_one("execute p").unwrap().rows,
        [[Int(1)], [Int(2)]]
    );
    assert!(db.execute_one("prepare q as insert into t select x, x in (1) from (values (null), ('1'), (2)) v(x) returning i").is_err());
    assert_eq!(
        db.execute_one("execute q(3)").unwrap().rows,
        [[Int(3)], [Int(1)], [Int(2)]]
    );
}

#[test]
fn membership_values_resolve_untyped_parameters_at_execution() {
    let mut db = Session::default();
    db.execute(
        "create table t(b bool);
        prepare p as insert into t select 1 in (values (?), ('1'), (2)) returning b",
    )
    .unwrap();
    for first in ["NULL", "?::varchar"] {
        assert!(
            db.execute_one(&format!(
                "prepare p as insert into t select 1 in (values ({first}), ('1'), (2))"
            ))
            .is_err()
        );
    }
    assert!(db.execute_one("execute p('1')").is_err());
    assert_eq!(db.execute_one("execute p(3)").unwrap().rows, [[Bool(true)]]);
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [[Bool(true)]]
    );
}

#[test]
fn membership_binds_before_replacing_an_insert() {
    let mut db = Session::default();
    db.execute(
        "create table t(b bool);
        prepare p as insert into t values (true) returning b in (true,false)",
    )
    .unwrap();
    for replacement in [
        "values (1 in (missing, 2))",
        "select 1 in (missing, 2) returning b",
        "select ? in (select missing) returning b",
        "values (1 in (select 1, 2)) returning b",
        "select 1 in (select i from missing)",
        "values (true) returning b in (missing, false)",
        "values (true) returning b in (select true)",
        "values (true) returning (select true)",
        "values ((select true, false)) returning b",
        "select (select missing) returning b",
        "select * from (select (select missing)) s returning b",
        "(select (select missing)) returning b",
        "select * from (select (select true, false)) s",
        "values (true) returning b in (?, false)",
    ] {
        assert!(
            db.execute_one(&format!("prepare p as insert into t {replacement}"))
                .is_err(),
            "{replacement}"
        );
        assert_eq!(db.execute_one("execute p").unwrap().rows, [[Bool(true)]]);
    }
}

#[test]
fn scalar_insert_inputs_bind_without_executing_rows() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); create table u(i int);
         set variable x=1;
         prepare p as insert into t select (select 1) returning getvariable('x');
         prepare q as insert into t select (select i from u) returning getvariable('x');
         prepare r as insert into t select (select 1 union all select 2) returning i;
         set variable x=7",
    )
    .unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Int(1)]]);
    assert_eq!(db.execute_one("execute q").unwrap().rows, [[Int(7)]]);
    assert!(db.execute_one("execute r").is_err());
}

#[test]
fn membership_source_infers_input_types_and_detects_subquery_scans() {
    let mut db = Session::default();
    db.execute(
        "create table t(b bool); create table u(i int); insert into u values (1);
        prepare a as insert into t values (? in (1,2)) returning getvariable('x');
        prepare b as insert into t select 1 in (1,?) returning getvariable('x');
        prepare c as insert into t select ?::int in [1,2] returning getvariable('x');
        prepare d as insert into t values (? in (select 1)) returning getvariable('x');
        prepare e as insert into t select ? in (select i from u) returning getvariable('x');
        prepare f as insert into t select 1 in (select i from u) returning getvariable('x');
        set variable x=7",
    )
    .unwrap();
    for name in ["a", "b", "c", "d"] {
        assert_eq!(
            db.execute_one(&format!("execute {name}(1)")).unwrap().rows,
            [[Null]],
            "{name}"
        );
        assert_eq!(
            db.execute_one(&format!("execute {name}(1::bigint)"))
                .unwrap()
                .rows,
            [[Int(7)]],
            "{name}"
        );
    }
    assert_eq!(db.execute_one("execute e(1)").unwrap().rows, [[Int(7)]]);
    assert_eq!(db.execute_one("execute f").unwrap().rows, [[Int(7)]]);
}

#[test]
fn membership_binding_does_not_evaluate_select_or_returning() {
    let mut db = Session::default();
    db.execute(
        "create table t(b bool);
        prepare p as insert into t select 1 in ('bad',1) returning b;
        prepare q as insert into t values (true) returning 1 in ('bad',1);
        prepare r as insert into t select 1 in (select 'bad'::int) returning b",
    )
    .unwrap();
    for stmt in ["execute p", "execute q", "execute r"] {
        assert!(db.execute_one(stmt).is_err());
    }
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
}

#[test]
fn returning_matches_argument_types_by_placeholder_not_execution_order() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int,b smallint); set variable x=1;
         prepare p as insert into t values($2,$1) returning a,b,getvariable('x');
         prepare q as insert into t values($wide,$narrow) returning a,b,getvariable('x');
         set variable x=7",
    )
    .unwrap();
    for (call, expected) in [
        ("p(3::smallint,4)", 1),
        ("p(3,4::smallint)", 7),
        ("q(narrow:=3::smallint,wide:=4)", 1),
        ("q(narrow:=3,wide:=4::smallint)", 7),
    ] {
        assert_eq!(
            db.execute_one(&format!("execute {call}")).unwrap().rows,
            [[Int(4), SmallInt(3), Int(expected)]],
            "{call}"
        );
    }
}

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
fn update_from_uses_metadata_source_qualifiers_without_executing_templates() {
    let mut db = Session::default();
    db.execute(
        "create table dst(n varchar); insert into dst values ('initial');
         prepare p as delete from dst;
         update dst set n=duckdb_prepared_statements.name from duckdb_prepared_statements()",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select n from dst").unwrap().rows,
        [vec![Text("p".into())]]
    );
    db.execute_one("update dst set n=m.name from pg_catalog.pg_prepared_statements m")
        .unwrap();
    assert!(
        db.execute_one(
            "update dst set n=pg_prepared_statements.name from pg_prepared_statements m"
        )
        .is_err()
    );
    assert_eq!(
        db.execute_one("select n from dst").unwrap().rows,
        [vec![Text("p".into())]]
    );
}

#[test]
fn metadata_is_live_session_local_and_not_argument_text() {
    let mut db = Session::default();
    let mut other = db.connect();
    let batch = db
        .execute(
            "select * from duckdb_prepared_statements();
         prepare p as select $who, $WHO;
         execute p(who := 'private');
         select * from pg_catalog.pg_prepared_statements;
         prepare p as select $2, ?, $1, ?2;
         select statement, parameter_types from duckdb_prepared_statements();
         deallocate p;
         select * from pg_prepared_statements",
        )
        .unwrap();
    assert_eq!(
        batch[0].names,
        ["name", "statement", "parameter_types", "result_types"]
    );
    assert!(batch[0].rows.is_empty());
    assert_eq!(
        batch[3].names,
        [
            "name",
            "statement",
            "prepare_time",
            "parameter_types",
            "result_types",
            "from_sql",
            "generic_plans",
            "custom_plans"
        ]
    );
    assert_eq!(
        batch[3].rows,
        [vec![
            Text("p".into()),
            Text("SELECT $who, $who".into()),
            Null,
            types(&["UNKNOWN"]),
            Null,
            Null,
            Null,
            Null
        ]]
    );
    assert_eq!(
        batch[5].rows,
        [vec![
            Text("SELECT $2, $3, $1, $2".into()),
            types(&["UNKNOWN", "UNKNOWN", "UNKNOWN"])
        ]]
    );
    assert!(batch[7].rows.is_empty());

    db.execute_one("prepare own as select name from pg_prepared_statements")
        .unwrap();
    assert!(
        other
            .execute_one("select * from pg_prepared_statements")
            .unwrap()
            .rows
            .is_empty()
    );
    other.execute_one("prepare theirs as select 7").unwrap();
    assert_eq!(
        db.execute_one("execute own").unwrap().rows,
        [vec![Text("own".into())]]
    );
    db.execute_one("prepare second as select 2").unwrap();
    assert_eq!(db.execute_one("execute own").unwrap().rows.len(), 2);
}

#[test]
fn prepared_case_types_require_a_reusable_signature() {
    let mut db = Session::default();
    db.execute(
        "prepare a as select case when true then case when $1 then 2 else 3 end end::bigint;
         prepare b as select case when ? then 'yes' else 'no' end;
         prepare c as select case when true then $2::int else $1::int end;
         prepare d as select case when false then $1::int end;
         prepare e as select case when true then $1::int else 0 end;
         prepare f as select case when $flag then $v::int else $v::int end;
         prepare g as select case when $1 then 2 end where $1;
         prepare h as select case when true then ? end;
         prepare i as select case when true then ? else 1 end;
         prepare j as select coalesce(?, 1) + 1.25;
         prepare k as select coalesce(?, 1::double) + 1.25",
    )
    .unwrap();
    for source in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        assert_eq!(
            db.execute_one(&format!(
                "select name, result_types from {source} order by name"
            ))
            .unwrap()
            .rows,
            [
                vec![Text("a".into()), types(&["BIGINT"])],
                vec![Text("b".into()), types(&["VARCHAR"])],
                vec![Text("c".into()), types(&["INTEGER"])],
                vec![Text("d".into()), types(&["INTEGER"])],
                vec![Text("e".into()), types(&["INTEGER"])],
                vec![Text("f".into()), Null],
                vec![Text("g".into()), Null],
                vec![Text("h".into()), Null],
                vec![Text("i".into()), types(&["INTEGER"])],
                vec![Text("j".into()), Null],
                vec![Text("k".into()), types(&["DOUBLE"])],
            ]
        );
    }
    assert_eq!(db.execute_one("execute e(7)").unwrap().rows, [vec![Int(7)]]);
}

#[test]
fn metadata_binds_without_running_queries_or_mutations() {
    let mut db = Session::default();
    db.execute(
        "create table log_entries(v varchar);
        prepare add_row as insert into log_entries values ('a''b');
        prepare clear_rows as delete from log_entries;
        prepare change_rows as update log_entries set v = ?;
        prepare constants as select 123, 'abc', 2::double;
        prepare invalid_cast as select cast('oops' as integer);
        prepare scan_rows as select * from log_entries",
    )
    .unwrap();
    let out = db
        .execute_one("select * from duckdb_prepared_statements() order by name")
        .unwrap();
    assert_eq!(out.rows.len(), 6);
    assert_eq!(
        out.rows[0][1],
        Text("INSERT INTO log_entries (VALUES ('a''b'))".into())
    );
    for row in &out.rows[..3] {
        assert_eq!(row[3], types(&["BIGINT"]));
    }
    assert_eq!(out.rows[1][2], types(&["UNKNOWN"]));
    assert_eq!(out.rows[3][2], Null);
    assert_eq!(out.rows[3][3], types(&["INTEGER", "VARCHAR", "DOUBLE"]));
    assert_eq!(out.rows[4][3], types(&["INTEGER"]));
    assert_eq!(out.rows[5][3], Null);
    assert!(
        db.execute_one("select * from log_entries")
            .unwrap()
            .rows
            .is_empty()
    );
    db.execute_one("execute add_row").unwrap();
    assert!(db.execute_one("execute invalid_cast").is_err());
    let both = db.execute_one("select f.name from duckdb_prepared_statements() f join pg_prepared_statements p on f.name=p.name where p.parameter_types is not null").unwrap();
    assert_eq!(both.rows, [vec![Text("change_rows".into())]]);
    assert_eq!(
        db.execute_one("select * from log_entries").unwrap().rows,
        [vec![Text("a'b".into())]]
    );
}
fn types(names: &[&str]) -> pointer::Value {
    TextList(names.iter().map(|s| Some(s.to_string())).collect())
}

#[test]
fn returning_projections_do_not_report_changed_row_counts() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int);
         prepare ins as insert into t values (1) returning *;
         prepare upd as update t set i=2 returning i;
         prepare del as delete from t returning *",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select name, result_types from duckdb_prepared_statements() order by name")
            .unwrap()
            .rows,
        [
            vec![Text("del".into()), Null],
            vec![Text("ins".into()), types(&["INTEGER"])],
            vec![Text("upd".into()), Null]
        ]
    );
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
    assert_eq!(db.execute_one("execute ins").unwrap().rows, [vec![Int(1)]]);
}

#[test]
fn insert_returning_binds_the_transaction_schema_without_writing_or_evaluating() {
    let mut db = Session::default();
    db.execute(
        "begin; create table t(i int, label varchar);
         prepare p as insert into t values (?, 'ok') returning t.*, i+1 as next_i, i>0;
         prepare bad as insert into t values (2, 'bad') returning cast(label as integer)",
    )
    .unwrap();
    for source in [
        "pg_catalog.pg_prepared_statements",
        "duckdb_prepared_statements()",
    ] {
        assert_eq!(
            db.execute_one(&format!(
                "select name, result_types from {source} order by name"
            ))
            .unwrap()
            .rows,
            [
                vec![Text("bad".into()), types(&["INTEGER"])],
                vec![
                    Text("p".into()),
                    types(&["INTEGER", "VARCHAR", "INTEGER", "BOOLEAN"])
                ],
            ]
        );
    }
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
    assert_eq!(
        db.execute_one("execute p(1)").unwrap().rows,
        [vec![Int(1), Text("ok".into()), Int(2), Bool(true)]]
    );
    assert_eq!(
        db.execute_one("select i from t").unwrap().rows,
        [vec![Int(1)]]
    );
    assert!(db.execute_one("execute bad").is_err());
}

#[test]
fn failed_insert_binding_does_not_publish_metadata() {
    let mut db = Session::default();
    db.execute_one("create table t(i int, label varchar)")
        .unwrap();
    for sql in [
        "prepare unknown_result as insert into t values (3, 'x') returning ?",
        "prepare unresolved as insert into missing values (4) returning *",
    ] {
        assert!(db.execute_one(sql).is_err());
    }
    assert!(
        db.execute_one("select * from duckdb_prepared_statements()")
            .unwrap()
            .rows
            .is_empty()
    );
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
}

#[test]
fn mixed_source_division_converts_values_before_filtering() {
    let mut db = Session::default();
    let sql = "create table quotients as select v / 2::float as q
         from (values (1, 4::float), (2, 'bad')) t(k,v) where k=1";
    assert_eq!(db.execute_one(sql).unwrap_err(), "invalid numeric cast");
    db.execute_one(&sql.replace("bad", "8")).unwrap();
    assert_eq!(
        db.execute_one("select q from quotients").unwrap().rows,
        [vec![Float(2.)]]
    );
}

#[test]
fn metadata_uses_ordered_values_type_for_float_division() {
    let mut db = Session::default();
    let sql =
        "prepare p as select v / 2::float from (values (1, 4::float), (2, '8')) t(k,v) where k=1";
    db.execute_one(sql).unwrap();
    assert_eq!(
        db.execute_one("select result_types from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [vec![types(&["FLOAT"])]]
    );
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Float(2.)]]);
    assert_eq!(
        db.execute(&format!("{}; execute p", sql.replace("'8'", "'bad'")))
            .unwrap_err(),
        "invalid numeric cast"
    );
}

#[test]
fn integer_division_metadata_accepts_source_not_projection_parameters() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    assert!(
        db.execute_one("prepare p as insert into t values (4) returning i / ?, ? / i")
            .is_err()
    );
    db.execute_one("prepare p as insert into t values (?) returning i / 2, 8 / i")
        .unwrap();
    assert_eq!(
        db.execute_one("select result_types from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [vec![types(&["DOUBLE", "DOUBLE"])]]
    );
    assert_eq!(
        db.execute_one("execute p(4)").unwrap().rows,
        [vec![Real(2.), Real(2.)]]
    );
}

#[test]
fn returning_sees_a_staged_column_drop() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int, b int, c varchar); begin;
                insert into t values (1,2,'old'); alter table t drop column b;
                prepare p as insert into t values (3,'new') returning *, t.c",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select result_types from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [vec![types(&["INTEGER", "VARCHAR", "VARCHAR"])]]
    );
    assert_eq!(
        db.execute_one("execute p").unwrap().rows,
        [vec![Int(3), Text("new".into()), Text("new".into())]]
    );
}

#[test]
fn fixed_aggregate_types_survive_mixed_float_division() {
    let mut db = Session::default();
    db.execute_one("prepare p as select sum(v / 2::float), product(v / 2::float),
        count(distinct v / 2::float) from (values (4::float), (6::double), ('bad')) t(v) where false").unwrap();
    assert_eq!(
        db.execute_one("select result_types from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [vec![types(&["DOUBLE", "DOUBLE", "BIGINT"])]]
    );
}

#[test]
fn returning_division_binds_float_and_double_without_projection_parameters() {
    let mut db = Session::default();
    db.execute_one("create table t(f float)").unwrap();
    assert!(
        db.execute_one("prepare p as insert into t values (4) returning f / ?")
            .is_err()
    );
    db.execute_one("prepare p as insert into t values (?) returning f / 2::float, f / 2::double")
        .unwrap();
    assert_eq!(
        db.execute_one("select result_types from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [vec![types(&["FLOAT", "DOUBLE"])]]
    );
    assert_eq!(
        db.execute_one("execute p(4)").unwrap().rows,
        [vec![Float(2.), Real(2.)]]
    );
}

#[test]
fn regex_lists_and_prepared_type_lists_share_a_type() {
    let mut db = Session::default();
    db.execute_one("prepare p as select regexp_extract_all('abc', '.')")
        .unwrap();
    assert_eq!(
        db.execute_one(
            "select result_types,
                    result_types = regexp_extract_all('VARCHAR[]', '.+'),
                    result_types < regexp_extract_all('b', '(a)?b', 1)
             from duckdb_prepared_statements()",
        )
        .unwrap()
        .rows,
        [vec![types(&["VARCHAR[]"]), Bool(true), Bool(true)]]
    );
}

#[test]
fn compact_table_shadowing_prepared_view_supports_bounded_pages() {
    let mut db = Session::default();
    db.execute(
        "create table src as select i from range(500001) t(i);
         create table pg_prepared_statements as select concat('old', i) as v from src;
         insert into pg_prepared_statements select concat('new', i) from src",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from pg_prepared_statements limit 2 offset 500000")
            .unwrap()
            .rows,
        [vec![Text("old500000".into())], vec![Text("new0".into())]]
    );
    assert!(
        db.execute_one("select * from pg_catalog.pg_prepared_statements limit 1")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn qualified_view_remains_available_when_shadowed() {
    let mut db = Session::default();
    db.execute(
        "create table pg_prepared_statements(i int);
        prepare p as select * from (values (cast('bad' as integer))) v",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from pg_prepared_statements")
            .unwrap()
            .names,
        ["i"]
    );
    assert_eq!(
        db.execute_one("select result_types from pg_catalog.pg_prepared_statements")
            .unwrap()
            .rows,
        [vec![types(&["INTEGER"])]]
    );
    assert!(db.execute_one("execute p").is_err());
    db.execute_one(r#"prepare scan as select * from "pg_prepared_statements""#)
        .unwrap();
    assert_eq!(db.execute_one("execute scan").unwrap().names, ["i"]);
    assert_eq!(
        db.execute_one(
            "select result_types from pg_catalog.pg_prepared_statements where name = 'scan'"
        )
        .unwrap()
        .rows,
        [vec![Null]]
    );
}

#[test]
fn repeated_values_parameters_keep_the_changed_row_count_type() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int);
        prepare a as insert into t(i) values ($1), ($1);
        prepare b as insert into t(i) select ?;
        prepare c as insert into t(i) values ($1), ($1) returning getvariable('x');
        create table u(b bool);
        prepare d as insert into u select ? in (select i from t);
        prepare e as insert into u select ? in (select i from t) returning b;
        prepare f as insert into u values (? in (1,2)) returning b",
    )
    .unwrap();
    for source in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        assert_eq!(
            db.execute_one(&format!(
                "select name,result_types from {source} order by name"
            ))
            .unwrap()
            .rows,
            [
                [Text("a".into()), types(&["BIGINT"])],
                [Text("b".into()), Null],
                [Text("c".into()), Null],
                [Text("d".into()), types(&["BIGINT"])],
                [Text("e".into()), Null],
                [Text("f".into()), types(&["BOOLEAN"])]
            ]
        );
    }
}

#[test]
fn rendered_select_sources_and_window_aliases_replay() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int);
        prepare p as insert into t select 3 returning abs(i), getvariable('x');
        prepare q as select date from (select row_number() over () as date) s;
        prepare r as select set from (select row_number() over () as set) s",
    )
    .unwrap();
    let statements = db
        .execute_one("select name, statement from duckdb_prepared_statements() order by name")
        .unwrap();
    assert_eq!(
        statements.rows[0][1],
        Text("INSERT INTO t SELECT 3 RETURNING abs(i), getvariable('x')".into())
    );
    for row in statements.rows {
        let [Text(name), Text(sql)] = row.as_slice() else {
            panic!()
        };
        assert_eq!(
            db.execute_one(sql).unwrap().rows,
            db.execute_one(&format!("execute {name}")).unwrap().rows
        );
    }
}

#[test]
fn cast_rendering_uses_boundaries_and_canonical_type_names() {
    let mut db = Session::default();
    db.execute("prepare p as select getvariable('x')::bigint, (1+2)::bigint, ?::int::bigint, cast(1 as int)").unwrap();
    let out = db
        .execute_one("select statement from duckdb_prepared_statements()")
        .unwrap();
    assert_eq!(out.rows, [[Text("SELECT CAST(getvariable('x') AS BIGINT), CAST((1 + 2) AS BIGINT), CAST(CAST($1 AS INTEGER) AS BIGINT), CAST(1 AS INTEGER)".into())]]);
}

#[test]
fn binary_display_preserves_precedence_casts_and_quoted_text() {
    let mut db = Session::default();
    db.execute(
        "prepare p as select $1::int+2*3 as n, ($1::int+1)::bigint, 'i + 1 > $1',
        $1::int<>0, 8-3-2, 10-(5-3);
        prepare q as select case when 1>0 then 1+2 else 2*3 end, abs(1+2)",
    )
    .unwrap();
    let expected = [
        "SELECT (CAST($1 AS INTEGER) + (2 * 3)) AS n, CAST((CAST($1 AS INTEGER) + 1) AS BIGINT), 'i + 1 > $1', (CAST($1 AS INTEGER) != 0), ((8 - 3) - 2), (10 - (5 - 3))",
        "SELECT CASE  WHEN ((1 > 0)) THEN ((1 + 2)) ELSE (2 * 3) END, abs((1 + 2))",
    ];
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        let rows = db
            .execute_one(&format!("select statement from {view} order by statement"))
            .unwrap()
            .rows;
        assert_eq!(rows, expected.map(|sql| [Text(sql.into())]));
    }
    db.execute_one(&format!("prepare replay as {}", expected[0]))
        .unwrap();
    assert_eq!(
        db.execute_one("execute replay(4)").unwrap().rows,
        db.execute_one("execute p(4)").unwrap().rows
    );
}

#[test]
fn conflict_updates_render_as_keywords_in_both_views() {
    let mut db = Session::default();
    db.execute("create table t(i int primary key);
        prepare p as insert into t as a values (?) on conflict (i) do update set i = excluded.i returning a.i").unwrap();
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        assert_eq!(db.execute_one(&format!("select statement from {view}")).unwrap().rows,
            [[Text("INSERT INTO t AS a (VALUES ($1)) ON CONFLICT (i) DO UPDATE SET i = excluded.i RETURNING a.i".into())]]);
    }
}

#[test]
fn rendered_source_stops_before_conflict_and_returning() {
    let mut db = Session::default();
    db.execute(r#"create table t("a""b" int primary key);
        prepare p as insert into t ("a""b") values (?), ($1) on conflict do nothing returning "a""b""#).unwrap();
    assert_eq!(
        db.execute_one("select statement from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [[Text(
            r#"INSERT INTO t ("a""b") (VALUES ($1), ($1)) ON CONFLICT DO NOTHING RETURNING "a""b""#
                .into()
        )]]
    );
}

#[test]
fn rendered_literals_preserve_adjacent_apostrophes_and_nested_quoting() {
    let mut db = Session::default();
    let nested = format!("{}'a''b'{}", "(".repeat(24), ")".repeat(24));
    for source in ["'a''''b'", "'a\\''b'", &nested] {
        db.execute_one(&format!("prepare p as select {source}"))
            .unwrap();
        let out = db
            .execute_one("select statement from duckdb_prepared_statements()")
            .unwrap();
        let Text(sql) = &out.rows[0][0] else { panic!() };
        assert_eq!(
            db.execute_one(sql).unwrap().rows,
            db.execute_one("execute p").unwrap().rows
        );
    }
}

#[test]
fn quoted_metadata_view_identifiers() {
    let mut db = Session::default();
    db.execute_one("prepare p as select 1").unwrap();
    for name in [
        r#""pg_prepared_statements""#,
        r#""PG_CATALOG"."pg_prepared_statements""#,
        r#"pg_catalog."pg_prepared_statements""#,
    ] {
        assert_eq!(
            db.execute_one(&format!("select name from {name}"))
                .unwrap()
                .rows,
            [vec![Text("p".into())]]
        );
    }
}

#[test]
fn skipped_ctas_binds_the_visible_prepared_view() {
    let mut db = Session::default();
    let sql = "create table if not exists t as select name from pg_prepared_statements";
    db.execute_one("create table t(i int)").unwrap();
    db.execute_one(sql).unwrap();
    db.execute_one("create table pg_prepared_statements(i int)")
        .unwrap();
    db.execute_one("create table if not exists t as select i from pg_prepared_statements")
        .unwrap();
    assert!(db.execute_one(sql).is_err());
}

#[test]
fn returning_metadata_uses_the_execution_target_scope() {
    let mut db = Session::default();
    db.execute_one("create table t(i int primary key)").unwrap();
    assert!(
        db.execute_one("prepare p as insert into t as a values (1) returning a.i")
            .is_err()
    );
    db.execute(
        "prepare p as insert into t as a values (1) returning t.i;
                prepare q as insert into t as a values (2) on conflict do nothing returning a.i",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select name,result_types from duckdb_prepared_statements() order by name")
            .unwrap()
            .rows,
        [
            vec![Text("p".into()), types(&["INTEGER"])],
            vec![Text("q".into()), Null]
        ]
    );
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(1)]]);
    assert_eq!(db.execute_one("execute q").unwrap().rows, [vec![Int(2)]]);
}

#[test]
fn conditional_returning_rejects_nested_parameters_without_replacing_metadata() {
    let mut db = Session::default();
    db.execute("create table t(f float); prepare p as insert into t values (?) returning f")
        .unwrap();
    for expr in [
        "nullif(f / ?,0)",
        "case when true then f / ? end",
        "coalesce(f / ?,null)",
    ] {
        assert!(
            db.execute_one(&format!(
                "prepare p as insert into t values (4) returning {expr}"
            ))
            .is_err()
        );
        assert_eq!(
            db.execute_one("select result_types from duckdb_prepared_statements()")
                .unwrap()
                .rows,
            [vec![types(&["FLOAT"])]],
            "{expr}"
        );
    }
    assert_eq!(
        db.execute_one("execute p(2::float)").unwrap().rows,
        [vec![Float(2.)]]
    );
}

#[test]
fn returning_metadata_distinguishes_unresolved_lists_and_sql_null_types() {
    let mut db = Session::default();
    db.execute("create table t(i int);
        prepare a as insert into t select ? returning i;
        prepare b as insert into t select 3 returning i;
        prepare c as insert into t values (?) returning current_setting('threads'), i / 2::float, null,
            getvariable('absent'), coalesce(i,getvariable('absent'))").unwrap();
    for source in [
        "pg_catalog.pg_prepared_statements",
        "duckdb_prepared_statements()",
    ] {
        assert_eq!(
            db.execute_one(&format!(
                "select name,result_types from {source} order by name"
            ))
            .unwrap()
            .rows,
            [
                vec![Text("a".into()), Null],
                vec![Text("b".into()), types(&["INTEGER"])],
                vec![
                    Text("c".into()),
                    types(&["BIGINT", "FLOAT", r#""NULL""#, r#""NULL""#, "INTEGER"])
                ],
            ]
        );
    }
}

#[test]
fn skipped_ctas_binds_nested_conditionals_like_execution() {
    let mut db = Session::default();
    let sql = "create table if not exists t as select coalesce(q,0) as a from
        (select case when true then v / 2::float end as q
         from (values (1,4::float),(2,'bad')) t(k,v) where k=1) d";
    assert_eq!(db.execute_one(sql).unwrap_err(), "invalid numeric cast");
    let sql = &sql.replace("bad", "8");
    db.execute_one(sql).unwrap();
    db.execute_one(sql).unwrap();
    assert_eq!(db.execute_one("select * from t").unwrap().rows.len(), 1);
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
fn shadowed_metadata_sources_rebind_returning_lookups() {
    let mut db = Session::default();
    db.execute("create table pg_prepared_statements(i int);
        insert into pg_prepared_statements values (1);
        create table t(b bool);
        set variable x=1;
        prepare p as insert into t select 1 in (select i from pg_prepared_statements) returning getvariable('x');
        prepare q as insert into t select 1 in (select 1 from pg_catalog.pg_prepared_statements) returning getvariable('x');
        set variable x=2").unwrap();
    assert_eq!(
        db.execute_one("select name,result_types from duckdb_prepared_statements() order by name")
            .unwrap()
            .rows,
        [
            [Text("p".into()), Null],
            [Text("q".into()), types(&["INTEGER"])]
        ]
    );
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Int(2)]]);
    assert_eq!(db.execute_one("execute q").unwrap().rows, [[Int(1)]]);
}

#[test]
fn searched_case_metadata_preserves_nested_arms_and_binding() {
    let mut db = Session::default();
    db.execute_one("prepare p as select case when true then case when $1 then 2 else 3 end when false then 5 end::bigint").unwrap();
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        let sql = format!("select statement, parameter_types from {view}");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [[
            Text("SELECT CAST(CASE  WHEN (true) THEN (CASE  WHEN ($1) THEN (2) ELSE 3 END) WHEN (false) THEN (5) ELSE NULL END AS BIGINT)".into()),
            types(&["UNKNOWN"])
        ]]);
    }
    for (arg, expected) in [("true", "2"), ("false", "3")] {
        let out = db.execute_one(&format!("execute p({arg})")).unwrap();
        assert_eq!(out.rows[0][0].to_string(), expected);
    }
}

#[test]
fn searched_case_display_leaves_literal_text_untouched() {
    let mut db = Session::default();
    db.execute_one("prepare p as select case when ? then 'WHEN TRUE THEN ?' else 'it''s END' end")
        .unwrap();
    let statement = "SELECT CASE  WHEN ($1) THEN ('WHEN TRUE THEN ?') ELSE 'it''s END' END";
    assert_eq!(
        db.execute_one("select statement from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [[Text(statement.into())]]
    );
    db.execute_one(&format!("prepare q as {statement}"))
        .unwrap();
    for name in ["p", "q"] {
        for (arg, expected) in [("true", "WHEN TRUE THEN ?"), ("false", "it's END")] {
            let out = db.execute_one(&format!("execute {name}({arg})")).unwrap();
            assert_eq!(out.rows, [[Text(expected.into())]]);
        }
    }
}

#[test]
fn casts_around_predicates_open_before_inner_arithmetic() {
    let mut db = Session::default();
    db.execute_one("prepare p as select 1::int + 2 is null::varchar, 1 + 2 in (1, 3)::varchar")
        .unwrap();
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        let out = db
            .execute_one(&format!("select statement from {view}"))
            .unwrap();
        let Text(sql) = &out.rows[0][0] else { panic!() };
        assert_eq!(
            db.execute_one(sql).unwrap().rows,
            db.execute_one("execute p").unwrap().rows
        );
    }
}

#[test]
fn plain_insert_display_omits_only_the_target_alias() {
    for (suffix, alias) in [("", ""), (" ON CONFLICT DO NOTHING", r#" AS "a""b""#)] {
        let mut db = Session::default();
        db.execute_one(r#"create table "t x" ("i v" integer primary key)"#)
            .unwrap();
        let target = if alias.is_empty() {
            r#""t x""#
        } else {
            r#""a""b""#
        };
        db.execute_one(&format!(r#"prepare p as insert into "t x" as "a""b" ("i v") values (?){suffix} returning {target}."i v" as "AS a", 'AS a'"#)).unwrap();
        let expected = format!(
            r#"INSERT INTO "t x"{alias} ("i v") (VALUES ($1)){suffix} RETURNING {target}."i v" AS "AS a", 'AS a'"#
        );
        for view in [
            "duckdb_prepared_statements()",
            "pg_catalog.pg_prepared_statements",
        ] {
            assert_eq!(
                db.execute_one(&format!("select statement from {view}"))
                    .unwrap()
                    .rows,
                [[Text(expected.clone())]]
            );
        }
        assert_eq!(
            db.execute_one("execute p(7)").unwrap().rows,
            [[Int(7), Text("AS a".into())]]
        );
    }
}

#[test]
fn prepared_values_preserve_narrow_types_for_fitting_literals() {
    let mut db = Session::default();
    db.execute_one(
        "prepare p as values (1::smallint, 2, 1::tinyint, 1::tinyint), (2, 1::smallint, 127, 128)",
    )
    .unwrap();
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        assert_eq!(
            db.execute_one(&format!("select result_types from {view}"))
                .unwrap()
                .rows,
            [[types(&["SMALLINT", "INTEGER", "TINYINT", "INTEGER"])]]
        );
    }
}

#[test]
fn prepared_division_metadata_keeps_prepare_time_mode() {
    let mut db = Session::default();
    db.execute("set integer_division=true; prepare p as select 5/2; set integer_division=false; prepare q as select 5/2").unwrap();
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        assert_eq!(
            db.execute_one(&format!(
                "select name,statement,result_types from {view} order by name"
            ))
            .unwrap()
            .rows,
            [
                vec![
                    Text("p".into()),
                    Text("SELECT (5 // 2)".into()),
                    types(&["INTEGER"])
                ],
                vec![
                    Text("q".into()),
                    Text("SELECT (5 / 2)".into()),
                    types(&["DOUBLE"])
                ]
            ]
        );
    }
}

#[test]
fn volatile_weighted_average_displays_only_source_arguments() {
    let mut db = Session::default();
    db.execute_one("prepare p as select weighted_avg(random()+?::int,1), ?::int")
        .unwrap();
    let sql = "SELECT weighted_avg((random() + CAST($1 AS INTEGER)), 1), CAST($2 AS INTEGER)";
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        assert_eq!(
            db.execute_one(&format!("select statement from {view}"))
                .unwrap()
                .rows,
            [vec![Text(sql.into())]]
        );
    }
    db.execute_one(&format!("prepare q as {sql}")).unwrap();
}

#[test]
fn fdiv_metadata_uses_the_quotient_width() {
    let mut db = Session::default();
    db.execute(
        "prepare p as select fdiv(v,2::float) from (values (1,4::float),(2,'8')) t(k,v) where k=1;
        prepare q as select fdiv(4::float,2)",
    )
    .unwrap();
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        assert_eq!(
            db.execute_one(&format!(
                "select name,result_types from {view} order by name"
            ))
            .unwrap()
            .rows,
            [
                vec![Text("p".into()), types(&["FLOAT"])],
                vec![Text("q".into()), types(&["FLOAT"])]
            ]
        );
    }
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Float(2.)]]);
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

#[test]
fn prepared_tokenize_binds_variable_only_at_execution() {
    let mut db = Session::default();
    db.execute(
        "set variable x='crea tab';
        prepare d as select * from sql_tokenize(getvariable('x'));
        set variable x='hello'",
    )
    .unwrap();
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        assert_eq!(
            db.execute_one(&format!("select result_types from {view}"))
                .unwrap()
                .rows,
            [[Null]]
        );
    }
    assert_eq!(
        db.execute_one("execute d").unwrap().rows,
        [[Int(0), Text("IDENTIFIER".into()), Text("hello".into())]]
    );
}

#[test]
fn union_order_settings_do_not_hide_prepared_types() {
    let mut db = Session::default();
    db.execute(
        "prepare p as select 1 union all select 2;
        prepare q as select 1 union all select current_setting('threads')",
    )
    .unwrap();
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        assert_eq!(
            db.execute_one(&format!(
                "select name,result_types from {view} order by name"
            ))
            .unwrap()
            .rows,
            [
                [Text("p".into()), types(&["INTEGER"])],
                [Text("q".into()), Null]
            ]
        );
    }
}

#[test]
fn union_metadata_distinguishes_decimals_from_floating_point() {
    let mut db = Session::default();
    db.execute(
        "prepare a as select 1.25 union all select 2.25;
        prepare b as select 1.25::double union all select 2.25;
        prepare c as select 1.25 union all select 2.25::double;
        prepare d as select 1.25 union all select 1;
        prepare e as select 1.25e0 union all select 2.25e0;
        prepare f as select 1.25::double, 2.25 union all select 3.25, 4.25;
        prepare g as select 1.25 union all select 2.25 order by 1;
        prepare h as select 1.25 union all select 2.25::float;
        prepare i as values (1.25) union all values (2.25)",
    )
    .unwrap();
    for view in [
        "duckdb_prepared_statements()",
        "pg_catalog.pg_prepared_statements",
    ] {
        let rows = db
            .execute_one(&format!(
                "select name,result_types from {view} order by name"
            ))
            .unwrap()
            .rows;
        assert_eq!(
            rows,
            [
                [Text("a".into()), Null],
                [Text("b".into()), types(&["DOUBLE"])],
                [Text("c".into()), types(&["DOUBLE"])],
                [Text("d".into()), Null],
                [Text("e".into()), types(&["DOUBLE"])],
                [Text("f".into()), Null],
                [Text("g".into()), Null],
                [Text("h".into()), types(&["FLOAT"])],
                [Text("i".into()), Null],
            ]
        );
    }
    for name in ["a", "b", "c", "e", "g", "i"] {
        assert_eq!(
            db.execute_one(&format!("execute {name}")).unwrap().rows,
            [[Real(1.25)], [Real(2.25)]]
        );
    }
}

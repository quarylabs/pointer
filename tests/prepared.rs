use pointer::{Session, Value::*};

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
         prepare bad as insert into t values (2, 'bad') returning cast(label as integer);
         prepare unknown_result as insert into t values (3, 'x') returning ?;
         prepare unresolved as insert into missing values (4) returning *",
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
                vec![Text("unknown_result".into()), Null],
                vec![Text("unresolved".into()), Null],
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
fn mixed_source_division_still_binds_after_filtering() {
    let mut db = Session::default();
    db.execute_one(
        "create table quotients as select v / 2::float as q
         from (values (1, 4), (2, 'bad')) t(k,v) where k=1",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select q from quotients").unwrap().rows,
        [vec![Real(2.)]]
    );
}

#[test]
fn metadata_does_not_promise_double_for_mixed_float_division() {
    let mut db = Session::default();
    db.execute_one(
        "prepare p as select v / 2::float from (values (1, 4::float), (2, 'bad')) t(k,v) where k=1",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select result_types from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [vec![Null]]
    );
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Float(2.)]]);
}

#[test]
fn integer_division_is_double_even_before_parameter_binding() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); prepare p as insert into t values (4) returning i / ?, ? / i",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select result_types from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [vec![types(&["DOUBLE", "DOUBLE"])]]
    );
    assert_eq!(
        db.execute_one("execute p(2::float, 8)").unwrap().rows,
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
fn returning_division_depends_on_the_bound_parameter_type() {
    let mut db = Session::default();
    db.execute("create table t(f float); prepare p as insert into t values (4) returning f / ?")
        .unwrap();
    assert_eq!(
        db.execute_one("select result_types from duckdb_prepared_statements()")
            .unwrap()
            .rows,
        [vec![Null]]
    );
    assert_eq!(
        db.execute_one("execute p(2::float)").unwrap().rows,
        [vec![Float(2.)]]
    );
    assert_eq!(
        db.execute_one("execute p(2::double)").unwrap().rows,
        [vec![Real(2.)]]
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
fn rendered_literals_preserve_adjacent_apostrophes_and_fallback_quoting() {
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
fn returning_metadata_uses_the_execution_target_alias() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int);
        prepare p as insert into t as a values (1) returning a.i;
        prepare q as insert into t as a values (2) returning t.i",
    )
    .unwrap();
    assert_eq!(
        db.execute_one(
            "select result_types from (select * from duckdb_prepared_statements() order by name) m"
        )
        .unwrap()
        .rows,
        [vec![types(&["INTEGER"])], vec![Null]]
    );
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(1)]]);
    assert!(db.execute_one("execute q").is_err());
}

#[test]
fn conditional_returning_keeps_unbound_float_width_unknown() {
    for expr in [
        "nullif(f / ?,0)",
        "case when true then f / ? end",
        "coalesce(f / ?,null)",
    ] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(f float); prepare p as insert into t values (4) returning {expr}"
        ))
        .unwrap();
        assert_eq!(
            db.execute_one("select result_types from duckdb_prepared_statements()")
                .unwrap()
                .rows,
            [vec![Null]],
            "{expr}"
        );
        assert_eq!(
            db.execute_one("execute p(2::float)").unwrap().rows,
            [vec![Float(2.)]]
        );
    }
}

#[test]
fn skipped_ctas_binds_nested_conditionals_like_execution() {
    let mut db = Session::default();
    let sql = "create table if not exists t as select coalesce(q,0) as a from
        (select case when true then v / 2::float end as q
         from (values (1,4::float),(2,'bad')) t(k,v) where k=1) d";
    db.execute_one(sql).unwrap();
    db.execute_one(sql).unwrap();
    assert_eq!(db.execute_one("select * from t").unwrap().rows.len(), 1);
}

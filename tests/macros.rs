use pointer::{Session, Value::*};

#[test]
fn bind_in_caller_scope_without_capturing_names() {
    let mut db = Session::default();
    let results = db
        .execute(
            "
        CREATE MACRO scale(X, factor) AS (x * factor);
        CREATE MACRO twice(n) AS scale(n, 2);
        CREATE MACRO project(x) AS (regexp_extract_all(x, '[a-z]'));
        SELECT twice(x+1), scale(2,x), project(s) FROM
            (VALUES (2,'a5c'),(NULL,NULL)) t(x,s) ORDER BY 1;
    ",
        )
        .unwrap();
    assert_eq!(
        results[3].rows,
        [
            vec![
                Int(6),
                Int(4),
                TextList(vec![Some("a".into()), Some("c".into())])
            ],
            vec![Null, Null, Null],
        ]
    );
    assert_eq!(
        db.execute_one("select TWICE(5::bigint)").unwrap().rows,
        [vec![BigInt(10)]]
    );
}

#[test]
fn repeated_parameters_and_prepared_calls() {
    let mut db = Session::default();
    let out = db
        .execute(
            "
        CREATE MACRO pair(x) AS concat(x, 'x', x);
        CREATE MACRO answer() AS 42;
        PREPARE p AS SELECT pair(?), answer();
        EXECUTE p('a');
        EXECUTE p('b');
    ",
        )
        .unwrap();
    assert_eq!(out[3].rows, [vec![Text("axa".into()), Int(42)]]);
    assert_eq!(out[4].rows, [vec![Text("bxb".into()), Int(42)]]);
}

#[test]
fn reject_invalid_definitions_and_calls_without_replacing_the_original() {
    let mut db = Session::default();
    db.execute_one("create macro twice(x) as x+x").unwrap();
    for sql in [
        "create macro TWICE(y) as y",
        "create macro bad(x,X) as x",
        "create macro bad(x) as x + y",
        "create macro bad(x) as x +",
        "create macro bad(x) as x; select 1",
        "select bad(2)",
        "select twice()",
        "select twice(1,2)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select twice(1+2)").unwrap().rows,
        [vec![Int(6)]]
    );
    let nested = format!("select {}1{}", "twice(".repeat(15), ")".repeat(15));
    assert!(
        db.execute_one(&nested)
            .unwrap_err()
            .contains("expansion limit")
    );
}

#[test]
fn catalog_visibility_and_rollback() {
    let mut db = Session::default();
    let mut other = db.connect();
    db.execute("begin; create macro foo(x) as x; select foo(1)")
        .unwrap();
    assert!(other.execute_one("select foo(1)").is_err());
    db.execute_one("rollback").unwrap();
    assert!(db.execute_one("select foo(1)").is_err());
    db.execute("begin; create macro foo(x) as x+1; commit")
        .unwrap();
    assert_eq!(
        other.execute_one("select foo(1)").unwrap().rows,
        [vec![Int(2)]]
    );
}

#[test]
fn restart_keeps_only_committed_macros() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute("create macro f(x) as x+1; begin; create macro g(x) as x-1")
        .unwrap();
    let mut reopened = db.restart().unwrap();
    assert_eq!(
        reopened.execute_one("select f(4)").unwrap().rows,
        [vec![Int(5)]]
    );
    assert!(reopened.execute_one("select g(4)").is_err());
}

#[test]
fn aborted_commit_and_conflicting_definitions_do_not_publish() {
    let mut db = Session::default();
    let mut other = db.connect();
    db.execute("begin; create macro abs(x) as x").unwrap();
    assert!(db.execute_one("select missing").is_err());
    assert_eq!(
        db.execute("commit; select abs(-3)").unwrap()[1].rows,
        [vec![Int(3)]]
    );
    db.execute("begin; create macro foo(x) as x; create macro bar(x) as x")
        .unwrap();
    other.execute_one("create macro foo(x) as x+1").unwrap();
    assert!(db.execute_one("commit").is_err());
    assert!(other.execute_one("select bar(1)").is_err());
    assert_eq!(
        other.execute_one("select foo(1)").unwrap().rows,
        [vec![Int(2)]]
    );
}

#[test]
fn macro_names_respect_sql_syntax_and_projection_scope() {
    let mut db = Session::default();
    let out = db
        .execute(
            r#"
        create macro "not"(x) as x;
        select not (true), "not"(true);
        create macro sum(x) as x;
        select sum(i), (sum(i)) from range(2) t(i);
    "#,
        )
        .unwrap();
    assert_eq!(out[1].rows, [vec![Bool(false), Bool(true)]]);
    assert_eq!(
        out[3].rows,
        [vec![BigInt(0), BigInt(0)], vec![BigInt(1), BigInt(1)]]
    );
}

#[test]
fn commit_in_batch_sees_local_and_concurrently_published_macros() {
    let mut db = Session::default();
    let mut other = db.connect();
    db.execute("begin; create macro local_fn(x) as x+1")
        .unwrap();
    other
        .execute_one("create macro remote_fn(x) as x*2")
        .unwrap();
    let out = db.execute("commit; select remote_fn(local_fn(2))").unwrap();
    assert_eq!(out[1].rows, [vec![Int(6)]]);
}

#[test]
fn row_counts_are_not_calls_to_a_count_macro() {
    let mut db = Session::default();
    db.execute_one("create macro count(x) as x+1").unwrap();
    assert_eq!(
        db.execute_one("select count(*), count() from range(3)")
            .unwrap()
            .rows,
        [vec![BigInt(3), BigInt(3)]]
    );
    assert_eq!(
        db.execute_one("select count(4)").unwrap().rows,
        [vec![Int(5)]]
    );
}

#[test]
fn parentheses_cannot_turn_a_row_count_into_a_scalar() {
    let mut db = Session::default();
    db.execute_one("create macro count() as 42").unwrap();
    assert_eq!(
        db.execute_one("select count() from range(3)").unwrap().rows,
        [vec![BigInt(3)]]
    );
    // As without the macro, aggregates inside scalar expressions are unsupported.
    assert!(db.execute_one("select (count()) from range(3)").is_err());
}

#[test]
fn prepared_macro_copies_get_independent_random_streams() {
    let mut db = Session::default();
    let out = db
        .execute(
            "
        create macro twice(x) as x+x;
        prepare p as select twice(random()) from range(3);
        select setseed(0.25);
        execute p;
        select setseed(0.25);
        select random()+random() from range(3);
    ",
        )
        .unwrap();
    assert_eq!(out[3].rows, out[5].rows);
}

#[test]
fn nested_macro_repeats_subqueries_but_not_parameter_numbers() {
    let mut db = Session::default();
    let out = db
        .execute(
            "
        create macro difference(x) as x-x;
        create macro nested(y) as difference(y);
        prepare p as select nested((select random()) + ?) <> 0, ?;
        select setseed(0.25);
        execute p(1, 42);
        select setseed(0.25);
        select ((select random()) + 1) - ((select random()) + 1) <> 0, 42;
    ",
        )
        .unwrap();
    assert_eq!(out[4].rows, [vec![Bool(true), Int(42)]]);
    assert_eq!(out[4].rows, out[6].rows);
}

#[test]
fn qualify_window_and_its_subquery_are_replayed_together() {
    let mut db = Session::default();
    db.execute_one("create macro twice(x) as x+x").unwrap();
    let out = db
        .execute_one(
            "
        select i from range(3) t(i)
        qualify row_number() over(order by i desc) = 3
            and twice(row_number() over(order by (select 1), i)) = 2
    ",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(0)]]);
}

#[test]
fn division_in_macro_bodies_keeps_the_definition_mode() {
    let mut db = Session::default();
    let out = db
        .execute(
            "
        create macro half(x) as x/2;
        set integer_division=true;
        create macro trunc_half(x) as x/2;
        select half(5), half(5/2);
        prepare p as select half(?)/2;
        reset integer_division;
        execute p(7);
        select trunc_half(5), half(5);
    ",
        )
        .unwrap();
    assert_eq!(out[3].rows, [vec![Real(2.5), Real(1.0)]]);
    assert_eq!(out[6].rows, [vec![Real(1.75)]]);
    assert_eq!(out[7].rows, [vec![Int(2), Real(2.5)]]);
}

#[test]
fn macro_division_folds_before_selecting_subqueries() {
    let mut db = Session::default();
    let result = db
        .execute(
            "
        set integer_division=true;
        create macro half(x) as x/2;
        create macro nested(x) as half(x);
        reset integer_division;
        select if(nested(3)=1, 7, (select i from range(2) t(i)));
        select case half(3) when 1 then 7 else (select i from range(2) t(i)) end;
    ",
        )
        .unwrap();
    assert_eq!(result[4].rows, [vec![BigInt(7)]]);
    assert_eq!(result[5].rows, result[4].rows);
}

#[test]
fn invalid_macro_capture_indexes_fail_before_writes_or_prepare_replacement() {
    let mut db = Session::default();
    db.execute("create table t(i int); prepare p as select 42; set integer_division=true")
        .unwrap();
    let invalid = "select regexp_extract('a','a',half(20))";
    assert!(
        db.execute(&format!(
            "create macro half(x) as x/2; prepare p as {invalid}"
        ))
        .is_err()
    );
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(42)]]);
    assert!(
        db.execute(&format!("insert into t values (1); {invalid}"))
            .is_err()
    );
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
    assert!(db.execute_one(&format!("prepare p as {invalid}")).is_err());
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(42)]]);
}

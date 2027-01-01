use pointer::{Session, Value::*};

#[test]
fn integer_ordering_distinguishes_literal_and_typed_arguments_per_execution() {
    let mut db = Session::default();
    db.execute_one("prepare p as select 2 < $1, $1 > 2, $1")
        .unwrap();
    for _ in 0..2 {
        assert_eq!(
            db.execute_one("execute p('10')").unwrap().rows,
            [vec![Bool(true), Bool(true), Text("10".into())]]
        );
        assert!(db.execute_one("execute p('10'::varchar)").is_err());
        assert_eq!(
            db.execute_one("execute p('bad')").unwrap_err(),
            "invalid numeric cast"
        );
    }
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

use pointer::{Session, Value::*};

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
        "select * from t order by x",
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

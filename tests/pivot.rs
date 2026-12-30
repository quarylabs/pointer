use pointer::{Session, Value::*};

fn sample() -> Session {
    let mut db = Session::default();
    db.execute(
        "create table t(g int,k int,h varchar,v int);
        insert into t values (1,10,'x',5),(1,10,'x',null),(2,2,'y',3),
        (3,null,'x',2),(null,2,'x',7),(null,2,'x',8)",
    )
    .unwrap();
    db
}

#[test]
fn optional_clauses_and_derived_source() {
    let mut db = sample();
    let total = db.execute_one("pivot t using sum(v)").unwrap();
    assert_eq!(total.names, ["sum(v)"]);
    assert_eq!(total.rows, [vec![HugeInt(25)]]);
    let groups = db.execute_one("pivot t group by (g) order by g").unwrap();
    assert_eq!(
        groups.rows,
        [vec![Int(1)], vec![Int(2)], vec![Int(3)], vec![Null]]
    );
    let counts = db
        .execute_one("pivot (select g,k from t) on k order by g")
        .unwrap();
    assert_eq!(counts.names, ["g", "10", "2"]);
    assert_eq!(
        counts.rows,
        [
            vec![Int(1), BigInt(2), BigInt(0)],
            vec![Int(2), BigInt(0), BigInt(1)],
            vec![Int(3), BigInt(0), BigInt(0)],
            vec![Null, BigInt(0), BigInt(2)],
        ]
    );
}

#[test]
fn expression_keys_and_sparse_averages() {
    let mut db = sample();
    let inferred = db
        .execute_one("pivot t on (k=2) using avg(v) group by h order by h")
        .unwrap();
    assert_eq!(inferred.names, ["h", "false", "true"]);
    assert_eq!(
        inferred.rows,
        [
            vec![Text("x".into()), Real(5.), Real(7.5)],
            vec![Text("y".into()), Null, Real(3.)],
        ]
    );
    let explicit = db
        .execute_one("pivot t on (k=2) in (true,false,null) using avg(v) group by h order by h")
        .unwrap();
    assert_eq!(explicit.names, ["h", "true", "false", "null"]);
    assert_eq!(
        explicit.rows,
        [
            vec![Text("x".into()), Real(7.5), Real(5.), Real(2.)],
            vec![Text("y".into()), Real(3.), Null, Null],
        ]
    );
}

#[test]
fn residual_columns_and_cartesian_axes() {
    let mut db = sample();
    let out = db
        .execute_one("pivot t on k using sum(v+g) order by h")
        .unwrap();
    assert_eq!(out.names, ["h", "10", "2"]);
    assert_eq!(
        out.rows,
        [
            vec![Text("x".into()), HugeInt(6), Null],
            vec![Text("y".into()), Null, HugeInt(5)]
        ]
    );
    let out = db
        .execute_one("pivot t on k,h using sum(v) order by g")
        .unwrap();
    assert_eq!(out.names, ["g", "10_x", "10_y", "2_x", "2_y"]);
    assert_eq!(out.rows[1], vec![Int(2), Null, Null, Null, HugeInt(3)]);
    let out = db
        .execute_one("pivot t on (k,h) in ('(10, x)') using sum(v) order by g")
        .unwrap();
    assert_eq!(out.rows[0], vec![Int(1), HugeInt(5)]);
}

#[test]
fn empty_input_retains_schema() {
    let mut db = Session::default();
    db.execute_one("create table t(g int,k int,h varchar,v int)")
        .unwrap();
    for (axis, names) in [
        ("k", vec!["g", "h"]),
        ("k,h", vec!["g"]),
        ("k in (1)", vec!["g", "h", "1"]),
        ("(k,h) in ('xx')", vec!["g", "xx"]),
        ("k in (2,1)", vec!["g", "h", "2", "1"]),
    ] {
        let out = db
            .execute_one(&format!("pivot t on {axis} using sum(v)"))
            .unwrap();
        assert_eq!(out.names, names);
        assert!(out.rows.is_empty());
    }
    let out = db
        .execute_one("pivot (select k,v from t) on k in (2,10) using sum(v)")
        .unwrap();
    assert_eq!(out.rows, [vec![Null, Null]]);
}

#[test]
fn invalid_and_excessively_wide_pivots() {
    let mut db = sample();
    for query in [
        "pivot t",
        "pivot t on 1",
        "pivot t on missing",
        "pivot t on k using v",
        "pivot t on k in (1,1)",
        "pivot t on k using sum(v) group by missing",
        "pivot range(400) r(i) on i,i",
    ] {
        assert!(db.execute_one(query).is_err(), "{query}");
    }
}

#[test]
fn tuple_text_preserves_field_boundaries() {
    let out = Session::default()
        .execute_one(
            "pivot (values ('a, b','c'),('a','b, c'),('NULL',null),(NULL,'NULL')) t(a,b) on (a,b)",
        )
        .unwrap();
    assert_eq!(
        out.names,
        [
            "('null', null)",
            "('a, b', c)",
            "(null, 'null')",
            "(a, 'b, c')"
        ]
    );
    assert_eq!(out.rows, [vec![BigInt(1); 4]]);
}

#[test]
fn derived_double_keys_and_extrema_are_widened() {
    let mut db = Session::default();
    for suffix in ["", " in (1.0)"] {
        let out = db
            .execute_one(&format!("pivot (values (1),(1.0)) t(x) on x{suffix}"))
            .unwrap();
        assert_eq!(out.names, ["1.0"]);
        assert_eq!(out.rows, [vec![BigInt(2)]]);
    }
    let out = db
        .execute_one("pivot (values (1,1),(2.0,2.0)) t(x,y) using min(y) group by x order by x")
        .unwrap();
    assert_eq!(out.rows[0], vec![Real(1.), Real(1.)]);
}

#[test]
fn skipped_creation_binds_dynamic_columns() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1);
        create table if not exists t as pivot t on i;
        create table if not exists t as select \"1\" from (pivot t on i)",
    )
    .unwrap();
    assert!(
        db.execute_one("create table if not exists t as select missing from (pivot t on i)")
            .is_err()
    );
    assert_eq!(db.execute_one("from t").unwrap().rows, [vec![Int(1)]]);
}

#[test]
fn subqueries_belong_in_the_source_not_pivot_expressions() {
    let mut db = sample();
    for query in [
        "pivot t on k + (select 1)",
        "create table if not exists t as pivot t on k + (select 1)",
        "pivot t on (k in (select 1))",
        "pivot t on k using sum(v + (select 1))",
    ] {
        assert!(db.execute_one(query).is_err(), "{query}");
    }
    let out = db
        .execute_one("pivot (select k from t where k = (select 2)) on k")
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(3)]]);
}

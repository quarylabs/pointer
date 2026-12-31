use pointer::{Session, Value::*};

#[test]
fn zero_divisor_depends_on_bound_numeric_type() {
    let mut db = Session::default();
    for sql in [
        "select 1%0",
        "select 1::tinyint%0::tinyint",
        "select 1::smallint%0::smallint",
        "select 1%0::bigint",
        "select 1::hugeint%0::hugeint",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "Division by zero",
            "{sql}"
        );
    }
    assert_eq!(
        db.execute_one("select '-170141183460469231731687303715884105728'::hugeint%(-1)")
            .unwrap()
            .rows,
        [vec![HugeInt(0)]]
    );
    let result = db
        .execute_one("select 1::float%0, 1%0::double, null%0, 1%null")
        .unwrap();
    assert!(matches!(result.rows[0][..], [Float(a),Real(b),Null,Null] if a.is_nan() && b.is_nan()));
    let result = db
        .execute_one("select i%j from (values (7,0),(5,2::double)) t(i,j)")
        .unwrap();
    assert!(matches!(result.rows[0][0], Real(x) if x.is_nan()));
    assert_eq!(result.rows[1], [Real(1.0)]);
}

#[test]
fn filter_does_not_protect_remainder_arguments() {
    let mut db = Session::default();
    db.execute(
        "create table t(i bigint,j int); insert into t values (7,2),(5,0),(null,0),(9,null)",
    )
    .unwrap();
    for sql in [
        "select first(i%j) filter(where j<>0) from t",
        "select first(i order by i%j) filter(where false) from t",
        "select first(1%0) filter(where false)",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "Division by zero",
            "{sql}"
        );
    }
    assert_eq!(
        db.execute_one("select count(i::double%j) from t")
            .unwrap()
            .rows,
        [vec![BigInt(2)]]
    );
    assert_eq!(
        db.execute_one("select i%j from t where j<>0").unwrap().rows,
        [vec![BigInt(1)]]
    );
}

#[test]
fn mixed_float_remainder_rounds_integers_once_even_in_constant_expressions() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select 9007199791611905::bigint%3::float, 9007199791611905::hugeint%3::float,
            regexp_extract('ab','(a)(b)',(16777217%2::float)::int)"
        )
        .unwrap()
        .rows,
        [vec![Float(0.0), Float(0.0), Text("ab".into())]]
    );
}

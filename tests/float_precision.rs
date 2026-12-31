use pointer::{Session, Value::*};

#[test]
fn float_precision_selects_storage_for_casts_and_columns() {
    // test/sql/types/numeric/float_precision.test; 2^24 + 1 exposes f32 rounding.
    let mut db = Session::default();
    let expected = [vec![
        Float(16777216.0),
        Float(16777216.0),
        Real(16777217.0),
        Real(16777217.0),
    ]];
    assert_eq!(
        db.execute_one(
            "select cast(16777217 as float(1)), 16777217::FlOaT(24),
                    cast(16777217 as float(25)), 16777217::float(53)"
        )
        .unwrap()
        .rows,
        expected
    );
    db.execute(
        "create table t(a float(1), b float(24), c float(25), d float(53));
         insert into t values (16777217, 16777217, 16777217, 16777217)",
    )
    .unwrap();
    assert_eq!(db.execute_one("select * from t").unwrap().rows, expected);
}

#[test]
fn null_casts_keep_the_bound_float_type() {
    let mut db = Session::default();
    db.execute(
        "create table t as select cast(null as float) as a,
         null::float(24) as b, null::float(25) as c",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select column_type from (describe t)")
            .unwrap()
            .rows,
        ["FLOAT", "FLOAT", "DOUBLE"].map(|ty| vec![Text(ty.into())])
    );
}

#[test]
fn float_precision_requires_one_integer_in_range() {
    let mut db = Session::default();
    for ty in [
        "float(0)",
        "float(54)",
        "float(-1)",
        "float(1.5)",
        "float(1e1)",
        "float()",
        "float(2,1)",
        "float(18446744073709551616)",
        "real(25)",
        "double(24)",
    ] {
        for sql in [
            format!("select cast(null as {ty})"),
            format!("create table t(i {ty})"),
        ] {
            assert!(db.execute_one(&sql).is_err(), "{sql}");
        }
    }
    db.execute_one("create table t(i float)").unwrap();
}

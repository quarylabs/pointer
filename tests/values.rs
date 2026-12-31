use pointer::{Session, Value::*};

#[test]
fn later_strings_cast_to_the_final_numeric_column_before_sorting() {
    let rows = Session::default()
        .execute_one(
            "select v, i, f from (values
                (1::double, 1, 1::float),
                ('inf', '2.5', '0.5'),
                ('-inf', null, null)
            ) t(v,i,f) order by v",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Real(f64::NEG_INFINITY), Null, Null],
            vec![Real(1.0), Int(1), Float(1.0)],
            vec![Real(f64::INFINITY), Int(3), Float(0.5)],
        ]
    );
    let rows = Session::default()
        .execute_one("values (null), (1), ('2.5'), (3::double)")
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Null],
            vec![Real(1.0)],
            vec![Real(2.5)],
            vec![Real(3.0)]
        ]
    );
}

#[test]
fn numeric_width_is_resolved_per_column_from_the_first_row() {
    let rows = Session::default()
        .execute_one("values (1::float, 9007199254740993), (2, 2::double), ('inf', 3)")
        .unwrap()
        .rows;
    assert_eq!(rows[0], [Float(1.0), BigInt(9007199254740993)]);
    assert_eq!(rows[1][0], Float(2.0));
    assert_eq!(rows[2][0], Float(f32::INFINITY));
}

#[test]
fn only_later_bare_strings_adopt_a_numeric_type() {
    let mut db = Session::default();
    for sql in [
        "values ('inf'), (1::double)",
        "values (null), ('1'), (2)",
        "values (1::double), ('2'::varchar)",
        "values (1::double), (concat('1','2'))",
        "values (1::double), ('2'::varchar) limit 0",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err().to_string(),
            "incompatible VALUES input types",
            "{sql}"
        );
    }
    assert_eq!(
        db.execute_one("values (1::double), ('foo')")
            .unwrap_err()
            .to_string(),
        "invalid numeric cast"
    );
    assert!(
        db.execute_one("values (1::double), ('foo') limit 0")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn direct_insert_still_uses_destination_types() {
    let mut db = Session::default();
    db.execute_one("create table t(v varchar)").unwrap();
    db.execute_one("insert into t values (1), ('002')").unwrap();
    assert_eq!(
        db.execute_one("select v from t").unwrap().rows,
        [vec![Text("1".into())], vec![Text("002".into())]]
    );
}

#[test]
fn fitting_integers_preserve_narrow_width_before_a_string() {
    let rows = Session::default()
        .execute_one("values (1::tinyint,1::smallint), (2,2), ('003','004')")
        .unwrap()
        .rows;
    assert_eq!(rows[1], [TinyInt(2), SmallInt(2)]);
    assert_eq!(rows[2], [TinyInt(3), SmallInt(4)]);
}

#[test]
fn a_boolean_prefix_can_widen_to_integer_after_a_string() {
    let mut db = Session::default();
    db.execute_one("create table t as values (true), ('2'), (1)")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(1)], vec![Int(2)], vec![Int(1)]]
    );
}

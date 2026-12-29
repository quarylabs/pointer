use pointer::{Session, Value::*};

#[test]
fn extrema_ignore_nulls_and_preserve_float_values() {
    let rows = Session::default()
        .execute_one(
            "select least(null, a, b), greatest(b, null, a), least(greatest(a, b))
         from (values (2.25::float, -3.75::float), (null, 1::float), (null, null)) t(a,b)",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Float(-3.75), Float(2.25), Float(2.25)],
            vec![Float(1.0); 3],
            vec![Null; 3],
        ]
    );
}

#[test]
fn nan_sorts_after_positive_infinity() {
    let rows = Session::default()
        .execute_one(
            "select least('nan'::float, 'inf'::float), greatest('inf'::float, 'nan'::float),
                least('-inf'::float, 'nan'::float), greatest('nan'::float, 1::float)",
        )
        .unwrap()
        .rows;
    assert_eq!(rows[0][0], Float(f32::INFINITY));
    assert_eq!(rows[0][2], Float(f32::NEG_INFINITY));
    for i in [1, 3] {
        assert!(matches!(rows[0][i], Float(n) if n.is_nan()));
    }
}

#[test]
fn equal_zeros_keep_the_first_non_null_sign() {
    let rows = Session::default()
        .execute_one(
            "select least(null, a, b), greatest(a, b), least(b, a), greatest(null, b, a)
         from (values (-0.0::float, 0.0::float)) t(a,b)",
        )
        .unwrap()
        .rows;
    for (value, expected) in rows[0].iter().zip([-0.0_f32, -0.0, 0.0, 0.0]) {
        assert!(matches!(value, Float(n) if n.to_bits() == expected.to_bits()));
    }
}

#[test]
fn qualify_binds_extrema_arguments_to_projection_aliases() {
    let rows = Session::default()
        .execute_one(
            "select i::float as f from range(3) t(i)
             qualify row_number() over () > 0 and greatest(f, 1::float) > 1::float",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Float(2.0)]]);
}

#[test]
fn require_nonempty_float_arguments_and_bind_every_column() {
    for sql in [
        "select least()",
        "select greatest(1::float, true)",
        "select least(1::float, missing)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

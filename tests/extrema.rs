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
fn require_nonempty_numeric_arguments_and_bind_every_column() {
    for sql in [
        "select least()",
        "select greatest(1::float, true)",
        "select least(i, 'x'::varchar) from range(0) t(i)",
        "select greatest(null::boolean, null)",
        "select least(1::float, missing)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn integer_extrema_keep_precision_and_coerce_the_winner() {
    let rows = Session::default()
        .execute_one(
            "select least(9007199254740993,9007199254740992), greatest(null,1,0::bigint),
                least(null,null), least(3::float,2::bigint), greatest(1,2::double),
                greatest(9223372036854775807::bigint,9223372036854775808::hugeint)",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [vec![
            BigInt(9007199254740992),
            BigInt(1),
            Null,
            Float(2.0),
            Real(2.0),
            HugeInt(9223372036854775808),
        ]]
    );
}

#[test]
fn wide_integers_round_once_when_compared_as_float() {
    let rows = Session::default()
        .execute_one(
            "select greatest(18014399583223809::bigint, 0::float)::bigint,
                    least(-18014399583223809::hugeint, 0::float)::bigint",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [vec![BigInt(18014400656965632), BigInt(-18014400656965632)]]
    );
}

#[test]
fn narrow_literals_and_nullable_columns_determine_the_result_type() {
    let rows = Session::default()
        .execute_one(
            "select least(1, 2::tinyint), greatest(1::tinyint, 300),
                    least(2::tinyint, 3::smallint), greatest(1::float, null::double),
                    least(i, j, 5::tinyint)
             from (values (2::int, null::bigint), (null, 3::bigint)) t(i,j)",
        )
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 2);
    for (row, n) in rows.iter().zip([2, 3]) {
        assert_eq!(
            row,
            &[TinyInt(1), Int(300), SmallInt(2), Real(1.0), BigInt(n)]
        );
    }
}

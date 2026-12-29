use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn exact_decimal_ties_and_result_types() {
    assert_eq!(
        row(
            "select round(0.125,2), round_even(0.125,2), round_even(-0.135,2),
        trunc(-0.135,2), round(-1.5), trunc(-1.5), roundbankers(-2.5,0),
        round(12345678901234567890123456789012344.5::decimal(38,1),0)"
        ),
        [
            "0.13",
            "0.12",
            "-0.14",
            "-0.13",
            "-2",
            "-1",
            "-2",
            "12345678901234567890123456789012345"
        ]
    );
    assert_eq!(
        row("select typeof(round(1.230,1+1)), typeof(trunc(1.230,6)),
        typeof(round_even(9999::decimal(4,0),-1)), round(9999::decimal(4,0),-1),
        typeof(trunc(9999::decimal(4,0),-1)), typeof(round(1.230,-10))"),
        [
            "DECIMAL(4,2)",
            "DECIMAL(4,3)",
            "DECIMAL(5,0)",
            "10000",
            "DECIMAL(4,0)",
            "DECIMAL(4,0)"
        ]
    );
}

#[test]
fn beyond_width_preserves_nulls_and_boundary_carries() {
    assert_eq!(
        row(
            "select count(*),count(round(x,-20)),count(trunc(x,-20)),count(round_even(x,-20)),
        sum(round(x,-15)),sum(round_even(x,-16)),sum(trunc(x,-15))
        from (values (999999999999999.999::decimal(18,3)),(null)) t(x)"
        ),
        ["2", "1", "1", "1", "1000000000000000", "0", "0"]
    );
    assert_eq!(
        row("select round(null::decimal(38,3),-300), trunc(1.23,null),
        round(1.0,(-2147483648)::int), round(1e0,(-2147483648)::int),
        trunc(123,(-2147483648)::int), round_even(1.20,2147483647)"),
        ["NULL", "NULL", "0", "0.0", "0", "1.20"]
    );
}

#[test]
fn row_dependent_precision_and_floating_midpoints() {
    let out = Session::default()
        .execute_one(
            "select round(x,p), round_even(x,p), trunc(x,p)
        from (values (2.675::double,2),(0.125::double,2),(-25::double,-1),(1::double,null)) t(x,p)",
        )
        .unwrap();
    use Value::{Null, Real};
    assert_eq!(
        out.rows,
        [
            vec![Real(2.67), Real(2.67), Real(2.67)],
            vec![Real(0.13), Real(0.12), Real(0.12)],
            vec![Real(-30.), Real(-20.), Real(-20.)],
            vec![Null, Null, Null],
        ]
    );
    assert_eq!(
        row("select typeof(trunc(1::float,2)),round(42.12345::double,4),
        round(42.1235::double,1000), trunc(42::double,-1000),
        trunc('NaN'::float,2),round_even('inf'::double,-1000)"),
        ["FLOAT", "42.1234", "42.1235", "42.0", "NaN", "inf"]
    );
}

#[test]
fn integer_precision_keeps_exact_values_and_checks_overflow() {
    assert_eq!(
        row(
            "select trunc(340282366920938463463374607431768211455::uhugeint,-1),
        round(-45,-1),round_even(-45,-1),round_even(-35,-1),typeof(round(1::uinteger,2)),
        typeof(trunc(1::utinyint,-1)),typeof(round(1::tinyint,2))"
        ),
        [
            "340282366920938463463374607431768211450",
            "-50",
            "-40",
            "-40",
            "BIGINT",
            "UTINYINT",
            "TINYINT"
        ]
    );
    for op in ["round", "round_even"] {
        let err = Session::default()
            .execute_one_detailed(&format!("select {op}(127::tinyint,-1)"))
            .unwrap_err();
        assert_eq!(
            err.numeric_diagnostic(),
            Some((
                "Out of Range Error",
                format!("Overflow in {} of integer", op.to_uppercase()).as_str()
            ))
        );
    }
}

#[test]
fn invalid_arity_and_precision_fail_at_bind_time() {
    for sql in [
        "select round_even(1)",
        "select trunc(1,2,3)",
        "select round(1,1.5)",
        "select round(1,1::bigint)",
        "select trunc('x',1)",
        "select round(1.23,i) from (values (2)) t(i) where false",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

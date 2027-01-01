use pointer::{Session, Value::*};

#[test]
fn aliases_recover_lost_units_before_dividing() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "SELECT FSUM(x), sumKahan(x), kahan_sum(x), favg(x),
                favg(x) - '2251799813685248.5'::DOUBLE AS delta
         FROM (VALUES ('9007199254740992'::DOUBLE), (1), (NULL), (1), (0)) t(x)",
        )
        .unwrap();
    let sum = Real(9007199254740994.0);
    assert_eq!(
        out.rows,
        [vec![
            sum.clone(),
            sum.clone(),
            sum,
            Real(2251799813685248.5),
            Real(0.0)
        ]]
    );
}

#[test]
fn cancellation_and_counts_are_independent_per_group_and_projection() {
    let out = Session::default()
        .execute_one(
            "SELECT g, fsum(x), favg(x), fsum(-x)::INT AS neg, count(x)
         FROM (VALUES (0,NULL), (1,1e16), (2,1.0), (1,1.0), (2,1e100),
                      (1,NULL), (2,1.0), (1,-1e16), (2,-1e100), (3,NULL)) t(g,x)
         GROUP BY g ORDER BY g",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(0), Null, Null, Null, BigInt(0)],
            vec![Int(1), Real(1.0), Real(1.0 / 3.0), Int(-1), BigInt(3)],
            vec![Int(2), Real(2.0), Real(0.5), Int(-2), BigInt(4)],
            vec![Int(3), Null, Null, Null, BigInt(0)],
        ]
    );
}

#[test]
fn null_empty_and_filtered_inputs() {
    let mut db = Session::default();
    for sql in [
        "SELECT fsum(NULL), favg(NULL)",
        "SELECT fsum(i), favg(i) FROM range(3) t(i) WHERE false",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Null, Null]]);
    }
    assert_eq!(
        db.execute_one("SELECT fsum(i), favg(i::FLOAT) FROM range(4) t(i) WHERE i < 2")
            .unwrap()
            .rows,
        [vec![Real(1.0), Real(0.5)]]
    );
    assert!(
        db.execute_one("SELECT i, fsum(i) FROM range(0) t(i) GROUP BY i")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn finite_sum_near_double_limit_keeps_a_finite_correction() {
    let small = -3.0 * 2.0_f64.powi(970);
    let large = f64::MAX;
    for (a, b) in [(small, large), (large, small), (-small, -large)] {
        let sql = format!("SELECT fsum(x), favg(x) FROM (VALUES ({a:e}), ({b:e})) t(x)");
        let out = Session::default().execute_one(&sql).unwrap();
        assert_eq!(out.rows, [vec![Real(a + b), Real((a + b) / 2.0)]]);
    }
}

#[test]
fn nonfinite_sums_ignore_invalid_corrections() {
    for (values, expected) in [
        ("(1e308),(1e308),(-1e308)", f64::INFINITY),
        ("('-inf'::DOUBLE),(NULL),(-5.0)", f64::NEG_INFINITY),
        ("('-inf'::DOUBLE),('inf'::DOUBLE)", f64::NAN),
        ("(1.0),('nan'::DOUBLE)", f64::NAN),
    ] {
        let sql = format!("SELECT fsum(x), favg(x) FROM (VALUES {values}) t(x)");
        let out = Session::default().execute_one(&sql).unwrap();
        for value in &out.rows[0] {
            let Real(n) = value else { panic!("{value:?}") };
            assert!(*n == expected || n.is_nan() && expected.is_nan());
        }
    }
}

#[test]
fn distinct_on_another_aggregate_does_not_filter_compensated_inputs() {
    let out = Session::default()
        .execute_one(
            "SELECT sum(DISTINCT x), fsum(x), favg(x) FROM (VALUES (2), (2), (5), (NULL)) t(x)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![HugeInt(7), Real(9.0), Real(3.0)]]);
}

#[test]
fn casts_and_arithmetic_follow_the_aggregate_filter() {
    let out = Session::default()
        .execute_one(
            "SELECT fsum(i) FILTER (WHERE i < 2)::BIGINT,
                    favg(i) FILTER (WHERE i > 1) + 1 FROM range(4) t(i)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(1), Real(3.5)]]);
}

#[test]
fn filters_apply_independently_alongside_sample_deviation() {
    let out = Session::default()
        .execute_one(
            "SELECT fsum(i) FILTER (WHERE i < 2), favg(i) FILTER (WHERE i > 1),
                    stddev_samp(i) FROM range(4) t(i)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Real(1.0), Real(2.5), Real(1.2909944487358056)]]
    );
}

#[test]
fn accepts_narrow_integer_inputs() {
    let out = Session::default()
        .execute_one("SELECT fsum(i::TINYINT), favg(i::SMALLINT) FROM range(4) t(i)")
        .unwrap();
    assert_eq!(out.rows, [vec![Real(6.0), Real(1.5)]]);
}

#[test]
fn wide_inputs_and_casts_work_alongside_ordinary_reductions() {
    let out = Session::default()
        .execute_one(
            "SELECT fsum(i::HUGEINT)::BIGINT, favg(i), avg(i), count(i), sum(distinct i)
             FROM range(4) t(i)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![BigInt(6), Real(1.5), Real(1.5), BigInt(4), HugeInt(6)]]
    );
}

#[test]
fn projection_tails_bind_after_variables_and_parameters() {
    let batch = Session::default()
        .execute(
            "SET VARIABLE n=2;
             SELECT fsum(1) + coalesce(getvariable('n'), 0);
             PREPARE p AS SELECT favg(1) + coalesce(?, 0);
             EXECUTE p(3)",
        )
        .unwrap();
    assert_eq!(batch[1].rows, [vec![Real(3.0)]]);
    assert_eq!(batch[3].rows, [vec![Real(4.0)]]);
}

#[test]
fn rejects_invalid_arguments_even_without_rows() {
    for expr in [
        "fsum()",
        "favg(*)",
        "fsum(i,i)",
        "favg(true)",
        "fsum(i::VARCHAR)",
        "fsum(distinct i)",
        "favg(i) + i",
    ] {
        let sql = format!("SELECT {expr} FROM range(0) t(i)");
        assert!(Session::default().execute_one(&sql).is_err(), "{sql}");
    }
}

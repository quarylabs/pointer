use pointer::{Session, Value};

fn rows(sql: &str) -> Vec<Vec<String>> {
    Session::default()
        .execute_one(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| row.iter().map(Value::to_string).collect())
        .collect()
}

#[test]
fn preserves_type_scale_and_fraction_order() {
    for width in [4, 9, 18, 19, 38, 40] {
        let ty = format!("DECIMAL({width},2)");
        assert_eq!(
            rows(&format!(
                "select approx_quantile(d, 0.5), typeof(approx_quantile(d, 0.5)),
                        approx_quantile(d, [1,0.5,0,0.5]), typeof(approx_quantile(d, [0])),
                        approx_quantile(d, [])
                 from (values (1.00::{ty}), (1.01), (1.02), (1.03)) t(d)"
            )),
            [[
                "1.02",
                &ty,
                "[1.03, 1.02, 1.00, 1.02]",
                &format!("{ty}[]"),
                "[]"
            ]]
        );
    }
}

#[test]
fn ignores_nulls_and_keeps_interleaved_groups_separate() {
    assert_eq!(
        rows(
            "select g, approx_quantile(d, 0.5), approx_quantile(d, [0,1])
              from (values (1,NULL::decimal(9,2)), (2,1.25), (3,-7.75),
                           (2,NULL), (3,-1.25), (2,2.75)) t(g,d) group by g order by g"
        ),
        [
            ["1", "NULL", "NULL"],
            ["2", "2.00", "[1.25, 2.75]"],
            ["3", "-4.50", "[-7.75, -1.25]"]
        ]
    );
    for condition in ["true", "false"] {
        assert_eq!(
            rows(&format!(
                "select approx_quantile(d,0.5) is null, approx_quantile(d,[0,1]) is null,
                                  typeof(approx_quantile(d,[0]))
                           from (select NULL::decimal(18,2) d where {condition}) t"
            )),
            [["true", "true", "DECIMAL(18,2)[]"]]
        );
    }
}

#[test]
fn clamps_rounded_coefficients_and_respects_storage_rounding() {
    assert_eq!(
        rows(
            "select approx_quantile('9999999999999999.99'::decimal(18,2),0.5),
                     approx_quantile('-9999999999999999.99'::decimal(18,2),[0.5]),
                     approx_quantile(d::decimal(9,2),0.5),
                     approx_quantile(d::decimal(40,2),0.5)
              from (values (0.12), (0.13)) t(d)"
        ),
        [[
            "9999999999999999.99",
            "[-9999999999999999.99]",
            "0.12",
            "0.13"
        ]]
    );
}

#[test]
fn compresses_multiple_batches_like_duckdb() {
    assert_eq!(
        rows(
            "select approx_quantile(i::decimal(9,2),[0,0.1,0.5,0.99,1])
              from (select (i*i)%973 as i from range(10000) t(i)) t"
        ),
        [["[0.00, 82.92, 474.72, 961.25, 970.00]"]]
    );
}

#[test]
fn requires_constant_non_null_fractions_in_range_even_on_empty_input() {
    for q in ["NULL", "[0,NULL]", "-0.1", "[0,1.01]", "d"] {
        let sql = format!("select approx_quantile(d,{q}) from (select 0.25 d where false) t");
        assert!(Session::default().execute_one(&sql).is_err(), "{sql}");
    }
}

#[test]
fn fractions_bind_after_parameters_and_variables_are_available() {
    let mut db = Session::default();
    db.execute(
        "prepare q as select approx_quantile(x, ?) from (values (1.0),(3.0)) t(x);
                set variable p = 0.5",
    )
    .unwrap();
    for (sql, expected) in [
        ("execute q(0)", "1.0"),
        ("execute q([1,0])", "[3.0, 1.0]"),
        (
            "select approx_quantile(x, getvariable('p')) from (values (1.0),(3.0)) t(x)",
            "2.0",
        ),
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap().rows[0][0].to_string(),
            expected
        );
    }
    assert!(
        db.execute_one("select approx_quantile(1.5, getvariable('missing'))")
            .is_err()
    );
}

#[test]
fn type_inspection_binds_without_evaluating_row_casts() {
    assert_eq!(
        rows(
            "select typeof(approx_quantile(d::decimal(4,1),0.5)),
                     typeof(approx_quantile(d::decimal(4,1),[0.5])), count(*)
              from (values ('bad'),('worse')) t(d)"
        ),
        [["DECIMAL(4,1)", "DECIMAL(4,1)[]", "2"]]
    );
}

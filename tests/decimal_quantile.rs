use pointer::{Session, Value};

fn rows(sql: &str) -> Vec<Vec<String>> {
    Session::default()
        .execute_one(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| row.iter().map(ToString::to_string).collect())
        .collect()
}

#[test]
fn continuous_decimal_rank_and_type() {
    assert_eq!(
        rows(
            "select typeof(q), q from (select quantile_cont(x, 0.5) q
              from (values (1.5::decimal(4,1)), (2.5), (3.5)) v(x)) t"
        ),
        [["DECIMAL(4,1)", "2.5"]]
    );
    assert_eq!(
        rows(
            "select g, quantile_cont(x, .25), quantile_cont(x, -.25),
              quantile_cont(x, 1/2), quantile_cont(x, 0), quantile_cont(x, 1)
              from (values (0,null::decimal(9,2)), (1,9.00), (2,null), (1,3.00),
              (3,7.00), (1,null), (1,4.00), (1,1.00), (4,null)) t(g,x)
              group by g order by g"
        ),
        [
            ["0", "NULL", "NULL", "NULL", "NULL", "NULL"],
            ["1", "2.50", "5.25", "3.50", "1.00", "9.00"],
            ["2", "NULL", "NULL", "NULL", "NULL", "NULL"],
            ["3", "7.00", "7.00", "7.00", "7.00", "7.00"],
            ["4", "NULL", "NULL", "NULL", "NULL", "NULL"],
        ]
    );
}

#[test]
fn interpolation_truncates_the_sum_or_the_offset_by_storage_width() {
    assert_eq!(
        rows(
            "select quantile_cont(x,.7), quantile_cont(x::decimal(19,0),.7)
              from (values ((-6)::decimal(9,0)),(4::decimal(9,0))) t(x)"
        ),
        [["0", "1"]]
    );
    assert_eq!(
        rows(
            "select quantile_cont(x,.5), quantile_cont(x::decimal(38,2),.5),
              quantile_cont(x::decimal(40,2),-.5)
              from (values (-90071992547409.97::decimal(18,2)),(-90071992547409.94)) t(x)"
        ),
        [[
            "-90071992547409.95",
            "-90071992547409.96",
            "-90071992547409.95"
        ]]
    );
    assert_eq!(
        rows(
            "select quantile_cont(x,.999), quantile_cont(x,.1), quantile_cont(x,.9)
              from (values ((-999999999999999999)::decimal(18,0)),(999999999999999999::decimal(18,0))) t(x)"
        ),
        [[
            "997999999999999997",
            "-799999999999999988",
            "800000000000000043"
        ]]
    );
    assert_eq!(
        rows("select quantile_cont(x,.5) from (values (-0.5::decimal(40,38)),(0.5)) t(x)"),
        [["0.00000000000000000000000000000000000000"]]
    );
}

#[test]
fn fraction_is_evaluated_after_statement_initialization() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "prepare q as select quantile_cont(x, ?) from (values (1.0),(3.0)) t(x);
         execute q(.25); execute q(.75);
         set variable p = .5;
         select quantile_cont(x, getvariable('p')) from (values (1.0),(3.0)) t(x)",
        )
        .unwrap();
    for (i, expected) in [(1, "1.5"), (2, "2.5"), (4, "2.0")] {
        assert_eq!(batch[i].rows[0][0].to_string(), expected);
    }
    assert!(db.execute_one("execute q(2)").is_err());
}

#[test]
fn empty_input_and_invalid_fractions() {
    let mut db = Session::default();
    for predicate in ["true", "false"] {
        let sql = format!(
            "select quantile_cont(x,.5) from (values (null::decimal(9,2))) t(x) where {predicate}"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [[Value::Null]]);
    }
    for fraction in ["null", "1.01", "-1.01", "x", "'NaN'::double"] {
        let sql = format!("select quantile_cont(x,{fraction}) from (values (1.5)) t(x)");
        assert!(db.execute_one(&sql).is_err(), "{fraction}");
    }
}

use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn exact_literals_promotion_and_formatting() {
    assert_eq!(
        row(
            "select typeof(42.), typeof(.34), typeof(-1.230), typeof(1.2e0),
        typeof(1::numeric), typeof(1::dec(4)), decimal '1.0', (-.1)::decimal(3,3)::varchar,
        0.1+0.2, 0.1+0.2=0.3, 5.50%2, -5.50%2, 0.125*0.2"
        ),
        [
            "DECIMAL(2,0)",
            "DECIMAL(2,2)",
            "DECIMAL(4,3)",
            "DOUBLE",
            "DECIMAL(18,3)",
            "DECIMAL(4,0)",
            "1.000",
            "-.100",
            "0.3",
            "true",
            "1.50",
            "-1.50",
            "0.0250"
        ]
    );
    assert_eq!(row("select typeof(1::decimal(38,2)+0.0001), typeof(1::decimal(18,3)*2), typeof(0.1::decimal(12,9)*0.1::decimal(12,9)),
        99999999999999999999999999999999999999.99+0.01, 9007199254740992.1>9007199254740992,
        9007199254740992.1>9007199254740992::bignum"),
        ["DECIMAL(41,4)","DECIMAL(18,3)","DECIMAL(24,18)","100000000000000000000000000000000000000.00","true","true"]);
}

#[test]
fn decimal_rounding_and_errors() {
    assert_eq!(
        row(
            "select '  -0.000001235e6 '::decimal(4,2), (-2.5)::int, 254.5::utinyint,
        try_cast(9.995 as decimal(3,2)), try_cast(true as dec(1,1)), false::decimal(1,1),
        try_cast('1e999999999' as decimal), '1e-999999999'::decimal, try_cast('1.2.3' as decimal),
        floor(-1.5), ceil(-1.5), trunc(-1.5), signbit(0::decimal(38,30)::float)"
        ),
        [
            "-1.24", "-3", "255", "NULL", "NULL", "0.0", "NULL", "0.000", "NULL", "-2", "-1", "-1",
            "false"
        ]
    );
    for sql in [
        "select 1::dec(0)",
        "select 0::dec(4,5)",
        "select 0::dec(4294967295,0)",
        "select 1::decimal(-1)",
        "select try_cast(99000000000000000.0*2 as decimal)",
        "select 1.0%0",
        "select try_cast(1::unknown as decimal)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn exact_division_uses_half_even() {
    assert_eq!(
        row(
            "select decimal_division(10.00,4.00),decimal_division(1,8,2),
        decimal_division(-3,8,2), decimal_division(12.34,3.5,0),typeof(decimal_division(10,4)),
        decimal_division(null::decimal,2),typeof(1.0/2)"
        ),
        [
            "2.500000",
            "0.12",
            "-0.38",
            "4",
            "DECIMAL(21,11)",
            "NULL",
            "DOUBLE"
        ]
    );
    for expr in [
        "decimal_division(1,0)",
        "decimal_division(1,2,-1)",
        "decimal_division(9.99,0.1::decimal(1,1),0)",
    ] {
        assert!(
            Session::default()
                .execute_one(&format!("select {expr}"))
                .is_err()
        );
    }
}

#[test]
fn grouping_order_and_atomic_writes() {
    let mut db = Session::default();
    db.execute("create table t(d decimal(22,3)); insert into t values (9007199254740992.001),(9007199254740992.002),(9007199254740992.0010),(null)").unwrap();
    assert!(db.execute_one("insert into t values (1),('1e30')").is_err());
    let out = db
        .execute_one("select d,count(*) from t group by d order by d")
        .unwrap();
    assert_eq!(out.rows.len(), 3);
    assert_eq!(out.rows[0][0].to_string(), "9007199254740992.001");
    assert_eq!(out.rows[0][1], Value::BigInt(2));
    assert_eq!(out.rows[2][0], Value::Null);
    let out = db
        .execute_one("select sum(d), count(distinct d),max(d) from t")
        .unwrap();
    assert_eq!(out.rows[0][0].to_string(), "27021597764222976.004");
    assert_eq!(out.rows[0][1], Value::BigInt(2));
    assert_eq!(out.rows[0][2].to_string(), "9007199254740992.002");
    assert!(
        db.execute_one("select sum(d) from (values (repeat('9',38)::decimal(38,0)),(1)) t(d)")
            .is_err()
    );
}

#[test]
fn wide_decimal_float_overflow() {
    assert_eq!(
        row(
            "select try_cast('1e40'::decimal(45,2) as float), try_cast('-2e308'::decimal(309,0) as double)"
        ),
        ["NULL", "NULL"]
    );
    let mut session = Session::default();
    session.execute_one("create table f(x float)").unwrap();
    assert!(
        session
            .execute_one("insert into f values (1), ('1e40'::decimal(45,2))")
            .is_err()
    );
    assert!(
        session
            .execute_one("select * from f")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn signed_unsigned_decimal_order() {
    let unsigned = "9007199254740993::uhugeint";
    for [left, right] in [["-1", unsigned], [unsigned, "-1"]] {
        for [a, b, c] in [
            ["0.1", left, right],
            [left, "0.1", right],
            [left, right, "0.1"],
        ] {
            let expected = if c == "0.1" {
                ["DOUBLE", "9007199254740992.0"]
            } else {
                ["DECIMAL(39,1)", "9007199254740993.0"]
            };
            for source in [
                format!("values ({a}),({b}),({c})"),
                format!("select {a} union all select {b} union all select {c}"),
            ] {
                let sql =
                    format!("select typeof(x), x from ({source}) t(x) order by x desc limit 1");
                assert_eq!(row(&sql), expected, "{sql}");
            }
        }
    }
}

#[test]
fn ordered_insert_uses_promoted_keys_without_rounding_stored_values() {
    let mut session = Session::default();
    session
        .execute_one("create table t(x decimal(20,1))")
        .unwrap();
    session.execute_one("insert into t values (9007199254740993.0), (9007199254740992.0), (1e20) order by 1 limit 1").unwrap();
    assert_eq!(
        session.execute_one("select * from t").unwrap().rows[0][0].to_string(),
        "9007199254740993.0"
    );
}

#[test]
fn distinct_decimal_aggregates_use_promoted_scale() {
    assert_eq!(
        row("select count(distinct x), min(distinct x), max(distinct x),
             sum(distinct x), product(distinct x)
             from (values (2), (2.0), (3), (null)) t(x)"),
        ["2", "2.0", "3.0", "5.0", "6.0"]
    );
    assert_eq!(
        row("select sum(distinct case when x=1 then 1.20 else 1.2 end) from range(3) t(x)"),
        ["1.20"]
    );
}

#[test]
fn described_defaults_preserve_decimal_literal_precision() {
    let mut db = Session::default();
    db.execute_one("create table t(x decimal default decimal_division(1, 3.), y decimal default 002.30, z decimal default .5)").unwrap();
    let columns = db.execute_one("describe t").unwrap();
    let defaults = columns
        .rows
        .iter()
        .map(|r| r[4].to_string())
        .collect::<Vec<_>>();
    assert_eq!(defaults, ["decimal_division(1, 3.)", "002.30", ".5"]);
    assert_eq!(row(&format!("select {}", defaults[0])), ["0.333333"]);
}

#[test]
fn decimal_average_and_mixed_between_use_double() {
    assert_eq!(
        row("select avg(x) from (values (1.5),(1.5),(3.0)) t(x)"),
        ["2.0"]
    );
    assert_eq!(
        row("select 9007199254740993.0 between 0e0 and 9007199254740992"),
        ["true"]
    );
}

#[test]
fn decimal_average_accumulates_before_rounding() {
    assert_eq!(
        row("select avg(x) from (values (9007199254740992.0),(1.0),(-9007199254740992.0)) t(x)"),
        ["0.3333333333333333"]
    );
}

#[test]
fn decimal_between_uses_float_bounds_at_single_precision() {
    assert_eq!(
        row(
            "select 16777217.0000000001 between 0::float and 16777216.9999999999,
                        16777216.1 between 0::float and 16777216.0"
        ),
        ["false", "true"]
    );
}

#[test]
fn direct_insert_sorts_exact_keys_before_destination_cast() {
    let source = "values (-1),(9007199254740992::uhugeint),(9007199254740993.0)";
    let mut db = Session::default();
    db.execute(&format!(
        "create table d(x decimal(40,1)); insert into d {source} order by 1 desc limit 1"
    ))
    .unwrap();
    assert_eq!(
        db.execute_one("select x from d").unwrap().rows[0][0].to_string(),
        "9007199254740993.0"
    );
    assert_eq!(
        row(&format!(
            "select typeof(x), x from ({source}) v(x) order by x desc limit 1"
        )),
        ["DOUBLE", "9007199254740992.0"]
    );
}

#[test]
fn mad_preserves_extreme_coefficients_and_interpolates_at_input_scale() {
    let max = "99999999999999999999999999999999999999";
    assert_eq!(
        row(&format!(
            "select mad(x) from (values ({max}::decimal(38,0)),(-{max}::decimal(38,0))) t(x)"
        )),
        [max]
    );
    assert_eq!(
        row(&format!(
            "select mad(x) from (values ({max}::decimal(38,0)),(-{max}::decimal(38,0)),(-{max}::decimal(38,0))) t(x)"
        )),
        ["0"]
    );
    assert_eq!(
        row(
            "select mad(i::decimal(18,0)), mad(i::decimal(38,0)), mad(i::decimal(39,0))
         from (values (-10),(-4),(-1),(1)) t(i)"
        ),
        ["2", "3", "3"]
    );
}

#[test]
fn grouped_average_only_rewrites_for_a_matching_sum_or_count() {
    let input = "from (values (9007199254740993::decimal(38,0),1),(0,1),(0,1),(null,1)) t(i,g)";
    let native = "3002399751580331.0";
    let rewritten = "3002399751580330.5";
    assert_eq!(
        row(&format!("select avg(i),mean(i) {input}")),
        [rewritten, rewritten]
    );
    assert_eq!(
        row(&format!(
            "select avg(i),mean(i),count(*),count(distinct i),sum(g) {input} group by g"
        )),
        [native, native, "4", "2", "4"]
    );
    for (predicate, expected) in [
        ("i is not null", rewritten),
        ("i >= 0", rewritten),
        ("g is not null", native),
    ] {
        assert_eq!(
            row(&format!(
                "select avg(i),count(*) {input} where {predicate} group by g"
            ))[0],
            expected
        );
    }
    assert_eq!(
        row(&format!(
            "select avg(coalesce(i,0)),count(coalesce(i,0)),avg(coalesce(i,1)) {input} where i is not null group by g"
        )),
        [rewritten, "3", native]
    );
    for shared in ["count(i)", "sum(i)"] {
        assert_eq!(
            row(&format!(
                "select mean(i),avg(i),{shared} {input} group by g"
            ))[..2],
            [rewritten, rewritten]
        );
    }
    assert_eq!(
        row(&format!(
            "select avg(-i),count(-i),avg(i) {input} group by g"
        )),
        ["-3002399751580330.5", "3", native]
    );
}

#[test]
fn native_decimal_average_keeps_scale_and_null_groups() {
    let input = "from (values (-9007199254740993::decimal(38,1),1),(0,1),(0,1),(null,2)) t(i,g)";
    let out = Session::default()
        .execute_one(&format!("select g,avg(i) {input} group by g order by g"))
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Value::Int(1), Value::Real(-3002399751580331.0)],
            vec![Value::Int(2), Value::Null]
        ]
    );
    assert_eq!(
        row("select avg(i),count(i) from (values (9007199254740993::decimal(39,0)),(0),(0)) t(i)"),
        ["3002399751580331.0", "3"]
    );
}

#[test]
fn native_average_rounds_through_extended_precision() {
    // One unit past a DOUBLE midpoint, but still a tie at extended precision.
    assert_eq!(
        row(
            "select avg(i),avg(-i) from (values (73786976294838214657::decimal(38,0),1)) t(i,g) group by g"
        ),
        ["7.378697629483821e19", "-7.378697629483821e19"]
    );
}

#[test]
fn wide_average_rounds_the_accumulated_byte_prefix() {
    assert_eq!(
        row(
            "select avg(i),avg(-i) from (values (170141183460469250630376607231319736321::decimal(39,0))) t(i)"
        ),
        ["1.7014118346046923e38", "-1.7014118346046923e38"]
    );
}

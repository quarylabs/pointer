use pointer::{Session, Value::*};

#[test]
fn distinct_sum_keeps_conditional_bignums_exact() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select sum(distinct x), count(distinct x) from
         (select if(i = 0, 1::uhugeint, 340282366920938463463374607431768211456) as x
          from range(3) t(i)) q",
        )
        .unwrap();
    assert_eq!(
        result.rows[0][0].to_string(),
        "340282366920938463463374607431768211457"
    );
    assert_eq!(result.rows[0][1], BigInt(2));
}

#[test]
fn typed_null_does_not_force_integers_through_bignum_on_insert() {
    let mut db = Session::default();
    db.execute("create table f(v float); insert into f values (1), (2::uhugeint), (null::bignum)")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from f").unwrap().rows,
        [vec![Float(1.)], vec![Float(2.)], vec![Null]]
    );
    assert!(db.execute_one("insert into f values (1::bignum)").is_err());
}

#[test]
fn mixed_derived_rows_use_the_bound_float_type() {
    let sql = "select x // 2::bignum, 5::bignum // x from (values (3),(3::double)) t(x)";
    assert_eq!(
        Session::default().execute_one(sql).unwrap().rows,
        vec![vec![Real(1.5), Real(5.0 / 3.0)]; 2]
    );
}

#[test]
fn mixed_integers_preserve_the_left_to_right_common_type() {
    let max = u128::MAX.to_string();
    let mut db = Session::default();
    for pair in [["-1", max.as_str()], [max.as_str(), "-1"]] {
        for position in 0..3 {
            let mut terms = pair.to_vec();
            terms.insert(position, "0::bignum");
            let [a, b, c] = terms.as_slice() else {
                unreachable!()
            };
            for source in [
                format!("values ({a}),({b}),({c})"),
                format!("select {a} union all select {b} union all select {c}"),
            ] {
                let sql =
                    format!("select typeof(x), x from ({source}) t(x) order by x desc limit 1");
                let result = db.execute_one(&sql).unwrap();
                if position == 2 {
                    assert_eq!(
                        result.rows,
                        [vec![Text("DOUBLE".into()), Real(u128::MAX as f64)]],
                        "{source}"
                    );
                } else {
                    assert_eq!(result.rows[0][0], Text("BIGNUM".into()), "{source}");
                    assert_eq!(result.rows[0][1].to_string(), max, "{source}");
                }
            }
        }
    }
}

#[test]
fn incompatible_sort_types_fail_before_comparison() {
    let sql = "values (1),(null::varchar),(repeat('9',400)::bignum),(2::double) order by 1";
    assert!(Session::default().execute_one(sql).is_err());
}

#[test]
fn decimal_text_and_binary_floats_round_differently() {
    let mut db = Session::default();
    let row = db
        .execute_one(
            "select typeof(0::varint), '-000.'::bignum::varchar,
        '-.5'::bignum::int, '2.5'::bignum::int, 2.5::double::bignum::int,
        (-3.5)::float::bignum::int, null::bignum,
        ('-2.5' || repeat('0', 65536))::bignum::int,
        ('0.' || repeat('0', 65536) || '9')::bignum::int",
        )
        .unwrap();
    assert_eq!(
        row.rows,
        [vec![
            Text("BIGNUM".into()),
            Text("0".into()),
            Int(-1),
            Int(3),
            Int(2),
            Int(-4),
            Null,
            Int(-3),
            Int(0)
        ]]
    );
    for bad in [
        "", ".", "+", "-+", "1.2.3", "1.5x", "1e3", " 1", "1 ", "1_0", "0x10", "ä",
    ] {
        let sql = format!("select '{bad}'::bignum");
        assert_eq!(
            db.execute_one_detailed(&sql)
                .unwrap_err()
                .numeric_diagnostic()
                .unwrap()
                .0,
            "Conversion Error"
        );
        let sql = format!("select try_cast('{bad}' as bignum)");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Null]]);
    }
}

#[test]
fn checked_narrowing_and_try_cast_only_catch_the_cast_itself() {
    let mut db = Session::default();
    let sql = format!(
        "select '{}'::bignum::hugeint, {}::uhugeint::bignum::uhugeint,
        try_cast(({}::bignum + 1) as uhugeint), try_cast((-1)::bignum as ubigint),
        try_cast(128::bignum as tinyint), try_cast('nan'::double as bignum),
        try_cast('inf'::float as bignum), try_cast(repeat('9',400)::bignum as double)",
        i128::MIN,
        u128::MAX,
        u128::MAX
    );
    assert_eq!(
        db.execute_one(&sql).unwrap().rows,
        [vec![
            HugeInt(i128::MIN),
            UHugeInt(u128::MAX),
            Null,
            Null,
            Null,
            Null,
            Null,
            Null
        ]]
    );
    for sql in [
        "select try_cast('bad'::bignum as int)",
        "select try_cast(1 // 0 as bignum)",
        "select try_cast(true as bignum)",
        "select try_cast('0xff' as int)",
        "select try_cast(missing as bignum)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn integer_comparisons_and_arithmetic_do_not_round_through_double() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select typeof(340282366920938463463374607431768211456),
        340282366920938463463374607431768211456 > 340282366920938463463374607431768211455,
        9007199254740993::bignum <> 9007199254740992,
        (18446744073709551616::bignum * 18446744073709551616::bignum - 1)::uhugeint,
        ((-7)::bignum // 3)::int, ((-7)::bignum % 3)::int,
        1::bignum < 1.5::float, 1::bignum + 1.5::float,
        18446744073709553665::bignum::double",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Text("BIGNUM".into()),
            Bool(true),
            Bool(true),
            UHugeInt(u128::MAX),
            Int(-2),
            Int(-1),
            Bool(true),
            Real(2.5),
            Real(18446744073709555712.0)
        ]]
    );
}

#[test]
fn ordered_inserts_do_not_round_the_stored_value() {
    let mut db = Session::default();
    db.execute("create table t(x uhugeint); insert into t values (340282366920938463463374607431768211455),(1) order by 1;
        create table b(x bignum); insert into b values (340282366920938463463374607431768211457),(1::double) order by 1").unwrap();
    assert_eq!(
        db.execute_one("select max(x) from t").unwrap().rows,
        [vec![UHugeInt(u128::MAX)]]
    );
    assert_eq!(
        db.execute_one("select max(x) from b").unwrap().rows[0][0].to_string(),
        "340282366920938463463374607431768211457"
    );
    assert!(
        db.execute_one(
            "insert into b values (1), (repeat('9',400)::bignum), (2::double) order by 1"
        )
        .is_err()
    );
}

#[test]
fn mixed_inserts_keep_exact_keys_and_sum_across_128_bits() {
    let mut db = Session::default();
    db.execute(
        "create table t(x bignum);
        insert into t values (340282366920938463463374607431768211457), (1::double),
        (340282366920938463463374607431768211456), ('001'::bignum), (null)",
    )
    .unwrap();
    let result = db
        .execute_one("select x::varchar, count(*) from t group by x order by 2 desc, 1")
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Text("1".into()), BigInt(2)],
            vec![
                Text("340282366920938463463374607431768211456".into()),
                BigInt(1)
            ],
            vec![
                Text("340282366920938463463374607431768211457".into()),
                BigInt(1)
            ],
            vec![Null, BigInt(1)]
        ]
    );
    let result = db
        .execute_one("select sum(x), count(distinct x) from t")
        .unwrap();
    assert_eq!(
        result.rows[0][0].to_string(),
        "680564733841876926926749214863536422915"
    );
    assert_eq!(result.rows[0][1], BigInt(3));
}

#[test]
fn incompatible_bignum_columns_fail_before_window_or_distinct() {
    let mut db = Session::default();
    for query in [
        "select rank() over(order by x) from (values (1),(repeat('9',400)::bignum),(2::double),(null::varchar)) t(x)",
        "select distinct x from (values (1),(1::bignum),(null::varchar)) t(x)",
        "select count(distinct x) from (values (1),(1::bignum),(null::varchar)) t(x)",
    ] {
        assert!(db.execute_one(query).is_err(), "{query}");
    }
}

#[test]
fn between_uses_bound_double_precision_for_bignum_limits() {
    let result = Session::default().execute_one(
        "select x * 9007199254740993 between 9007199254740992::bignum and 9007199254740992::bignum
         from (values (1),(null::double)) t(x)",
    ).unwrap();
    assert_eq!(result.rows, [vec![Bool(true)], vec![Null]]);
}

#[test]
fn mixed_text_inserts_use_the_bignum_destination() {
    let mut db = Session::default();
    db.execute("create table t(x bignum); insert into t values (1::bignum),('2')")
        .unwrap();
    assert_eq!(
        db.execute_one("select x::int from t order by x")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(2)]]
    );
}

#[test]
fn membership_values_coerce_strings_and_unsigned_to_bignum() {
    let result = Session::default()
        .execute_one(
            "select 1::bignum in (values (2::bignum), ('1')),
         340282366920938463463374607431768211456 in
         (values (340282366920938463463374607431768211456), (2::uhugeint))",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true), Bool(true)]]);
}

#[test]
fn ordered_integer_inserts_keep_bignum_keys_exact_after_unsigned_promotion() {
    for largest in [
        (num_bigint::BigInt::from(u128::MAX) + 1u8).to_string(),
        "9".repeat(400),
    ] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(x bignum); insert into t values (-1),({}),('{largest}'::bignum)
             order by 1 desc limit 1",
            u128::MAX
        ))
        .unwrap();
        assert_eq!(
            db.execute_one("select x from t").unwrap().rows[0][0].to_string(),
            largest
        );
    }
}

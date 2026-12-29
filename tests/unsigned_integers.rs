use pointer::{Session, Value::*};

#[test]
fn plain_text_casts_preserve_extremes_and_conversion_errors() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select '  +42  '::integer, '-000'::utinyint,
             '-170141183460469231731687303715884105728'::hugeint,
             '340282366920938463463374607431768211455'::uhugeint"
        )
        .unwrap()
        .rows,
        [vec![
            Int(42),
            UTinyInt(0),
            HugeInt(i128::MIN),
            UHugeInt(u128::MAX)
        ]]
    );
    for (sql, detail) in [
        ("select '128'::tinyint", "integer out of range"),
        ("select '256'::utinyint", "Could not convert string"),
        ("select '-1'::ubigint", "Could not convert string"),
    ] {
        assert_eq!(
            db.execute_one_detailed(sql)
                .unwrap_err()
                .numeric_diagnostic(),
            Some(("Conversion Error", detail))
        );
    }
}

#[test]
fn unsigned_text_rounds_before_narrowing_without_float_loss() {
    let mut db = Session::default();
    for (ty, max, value) in [
        ("utinyint", 255, UTinyInt(u8::MAX)),
        ("usmallint", 65535, USmallInt(u16::MAX)),
        ("uinteger", 4294967295, UInt(u32::MAX)),
        ("ubigint", u64::MAX.into(), UBigInt(u64::MAX)),
        ("uhugeint", u128::MAX, UHugeInt(u128::MAX)),
    ] {
        let sql = format!(
            "select '{max}.1'::{ty}, '{}.5'::{ty}, '{max}0e-1'::{ty}, {max}::{ty}, null::{ty}",
            max - 1
        );
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            [vec![
                value.clone(),
                value.clone(),
                value.clone(),
                value,
                Null
            ]]
        );
        for bad in [
            format!("'{max}.5'"),
            format!("'{max}e1'"),
            "'-1'".into(),
            "(-1)".into(),
        ] {
            let sql = format!("select {bad}::{ty}");
            let error = db.execute_one_detailed(&sql).unwrap_err();
            assert_eq!(
                error.numeric_diagnostic().unwrap().0,
                "Conversion Error",
                "{sql}"
            );
        }
    }
    assert_eq!(db.execute_one("select '-00'::uint8, '1e-32768'::uint16, '0e32767'::uint32, '1844674407370955161.5e1'::uint64, '34028236692093846346337460743176821145.5e1'::uhugeint").unwrap().rows,
        [vec![UTinyInt(0), USmallInt(0), UInt(0), UBigInt(u64::MAX), UHugeInt(u128::MAX)]]);
    for sql in [
        "select '1e-32769'::integer",
        "select '0e32768'::utinyint",
        "select '340282366920938463463374607431768211456'::uhugeint",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn unsigned_casts_check_both_ends_and_preserve_exact_integers() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select 254.5::utinyint, '253.5'::utinyint, true::usmallint,
        2::utinyint::boolean, 18446744073709551615::ubigint::hugeint,
        340282366920938463463374607431768211455::varchar,
        1.7014118346046923e38::uhugeint"
        )
        .unwrap()
        .rows,
        [vec![
            UTinyInt(254),
            UTinyInt(254),
            USmallInt(1),
            Bool(true),
            HugeInt(u64::MAX.into()),
            Text(u128::MAX.to_string()),
            UHugeInt(1 << 127)
        ]]
    );
    for sql in [
        "select 255.5::utinyint",
        "select 256::usmallint::utinyint",
        "select 18446744073709551615::ubigint::bigint",
        "select 170141183460469231731687303715884105728::hugeint",
        "select 3.402823669209385e38::uhugeint",
        "select 'nan'::double::ubigint",
        "select '-inf'::double::utinyint",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "integer out of range",
            "{sql}"
        );
    }
}

#[test]
fn arithmetic_widens_mixed_types_and_checks_unsigned_results() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select 255::utinyint + 1::smallint, 1::bigint + 255::utinyint")
            .unwrap()
            .rows,
        [vec![SmallInt(256), BigInt(256)]]
    );
    assert_eq!(
        db.execute_one(
            "select 1::utinyint + 254, 1::utinyint + 1::tinyint,
        1::uinteger + 1::integer, 1::ubigint + -1, 1::uhugeint + -1,
        0::ubigint + 18446744073709551615, 340282366920938463463374607431768211455 // 2,
        340282366920938463463374607431768211455 % 2,
        170141183460469231731687303715884105728 > 170141183460469231731687303715884105727"
        )
        .unwrap()
        .rows,
        [vec![
            UTinyInt(255),
            SmallInt(2),
            BigInt(2),
            HugeInt(0),
            Real(0.),
            UBigInt(u64::MAX),
            UHugeInt(u128::MAX / 2),
            UHugeInt(1),
            Bool(true)
        ]]
    );
    for sql in [
        "select 255::utinyint+1",
        "select 0::ubigint-1",
        "select 340282366920938463463374607431768211455+1",
        "select 18446744073709551616::uhugeint * 18446744073709551616::uhugeint",
        "select -(1::uhugeint)",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "integer overflow",
            "{sql}"
        );
    }
}

#[test]
fn mixed_unsigned_derived_columns_use_double_before_arithmetic() {
    let mut db = Session::default();
    for sql in [
        "select x//2 from (values (3::int),(1::uhugeint) limit 1) t(x)",
        "select x//2 from (values (3::int),(1::uhugeint)) t(x) limit 1",
        "select x//2 from (select 3::int union all select 1::uhugeint where false) t(x)",
        "select x//2 from (values (3::int),(null::uhugeint)) t(x) limit 1",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap().rows,
            [vec![Real(1.5)]],
            "{sql}"
        );
    }
    for source in [
        "values (1::uhugeint),(-1)",
        "select 1::uhugeint union all select -1",
    ] {
        let sql = format!("select x-2::uhugeint, x-2 from ({source}) t(x)");
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            [vec![Real(-1.), Real(-1.)], vec![Real(-3.), Real(-3.)]]
        );
    }
    db.execute("create table t(x uhugeint); insert into t values (340282366920938463463374607431768211455),(1)").unwrap();
    assert_eq!(
        db.execute_one("select max(x) from t").unwrap().rows,
        [vec![UHugeInt(u128::MAX)]]
    );
}

#[test]
fn membership_compares_adjacent_unsigned_values_exactly() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select 340282366920938463463374607431768211455::uhugeint in
             (values (340282366920938463463374607431768211454::uhugeint))"
        )
        .unwrap()
        .rows,
        [vec![Bool(false)]]
    );
}

#[test]
fn unsigned_literals_and_distinct_sums_keep_their_bound_types() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select avg(x) from (values
             (340282366920938463463374607431768211455::uhugeint),(1::uhugeint)) t(x)"
        )
        .unwrap()
        .rows,
        [vec![Real((1_u128 << 127) as f64)]]
    );
    assert_eq!(
        db.execute_one(
            "select typeof(x), typeof(case when true then x else 0 end),
             coalesce(null::utinyint, 3) from (values (1::utinyint),(2)) t(x)"
        )
        .unwrap()
        .rows,
        vec![
            vec![
                Text("UTINYINT".into()),
                Text("UTINYINT".into()),
                UTinyInt(3)
            ];
            2
        ]
    );
    assert_eq!(
        db.execute_one(
            "select sum(distinct x), count(distinct x) from
             (values (340282366920938463463374607431768211455::uhugeint),(0),(0)) t(x)"
        )
        .unwrap()
        .rows,
        [vec![UHugeInt(u128::MAX), BigInt(2)]]
    );
}

#[test]
fn full_width_keys_survive_grouping_sorting_and_atomic_writes() {
    let mut db = Session::default();
    db.execute(
        "create table t(x uhugeint, y utinyint);
        insert into t values (340282366920938463463374607431768211455,1),
        (340282366920938463463374607431768211454,2),
        (340282366920938463463374607431768211455,3),(null,null)",
    )
    .unwrap();
    for sql in [
        "insert into t values (0,0),(1,256)",
        "update t set y=y+253",
        "select sum(x) from t",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select x,sum(y) from t group by x order by x")
            .unwrap()
            .rows,
        [
            vec![UHugeInt(u128::MAX - 1), HugeInt(2)],
            vec![UHugeInt(u128::MAX), HugeInt(4)],
            vec![Null, Null]
        ]
    );
    assert_eq!(
        db.execute_one("select count(distinct x),min(x),max(x) from t")
            .unwrap()
            .rows,
        [vec![
            BigInt(2),
            UHugeInt(u128::MAX - 1),
            UHugeInt(u128::MAX)
        ]]
    );
    assert_eq!(
        db.execute_one("select sum(x) from t where y=1")
            .unwrap()
            .rows,
        [vec![UHugeInt(u128::MAX)]]
    );
}

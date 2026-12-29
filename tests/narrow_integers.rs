use pointer::{Session, Value::*};

#[test]
fn constant_integer_reductions_respect_partial_and_null_matches() {
    for (ty, one) in [
        ("tinyint", TinyInt(1)),
        ("smallint", SmallInt(1)),
        ("integer", Int(1)),
        ("bigint", BigInt(1)),
        ("hugeint", HugeInt(1)),
    ] {
        let mut db = Session::default();
        db.execute_one(&format!("create table a as select 1::{ty} i from range(5)"))
            .unwrap();
        let query = "select min(i), max(i), avg(i), count(*), count(i) from a where i=1";
        let expected = [vec![one.clone(), one, Real(1.0), BigInt(5), BigInt(5)]];
        assert_eq!(db.execute_one(query).unwrap().rows, expected);
        db.execute_one("insert into a values (null), (2)").unwrap();
        assert_eq!(db.execute_one(query).unwrap().rows, expected);
    }
}

#[test]
fn narrow_casts_check_bounds_after_rounding() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select (-128)::int1, '126.5'::tinyint, (-32768)::int2, 32767::short,
                    2.5::double::int16, 128::int8, null::tinyint, concat((-12)::tinyint, 3::smallint)"
        )
        .unwrap()
        .rows,
        [vec![
            TinyInt(-128),
            TinyInt(127),
            SmallInt(-32768),
            SmallInt(32767),
            SmallInt(2),
            BigInt(128),
            Null,
            Text("-123".into())
        ]]
    );
    for sql in [
        "select (-129)::tinyint",
        "select 128::tinyint",
        "select '127.5'::tinyint",
        "select (-32769)::smallint",
        "select 32768::smallint",
        "select 32767.5::smallint",
        "select 9223372036854775808::tinyint",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "integer out of range",
            "{sql}"
        );
    }
}

#[test]
fn arithmetic_binds_fitting_literals_but_widens_typed_operands() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select 1::tinyint + -128, 2 * 3::smallint, 1::tinyint + 128,
                    127::tinyint + 1::int, 127::tinyint + 1::smallint,
                    32767::smallint + 1::bigint, (-128)::tinyint % -1,
                    (-32768)::smallint % -1, 1::tinyint / 2"
        )
        .unwrap()
        .rows,
        [vec![
            TinyInt(-127),
            SmallInt(6),
            Int(129),
            Int(128),
            SmallInt(128),
            BigInt(32768),
            TinyInt(0),
            SmallInt(0),
            Real(0.5)
        ]]
    );
    for sql in [
        "select 127::tinyint + 1",
        "select (-128)::tinyint - 1::tinyint",
        "select 2 * 16384::smallint",
        "select 32767::smallint + 1::tinyint",
        "select (-128)::tinyint // -1",
        "select abs((-32768)::smallint)",
        "select -v from (values ((-128)::tinyint)) t(v)",
        "select -((-170141183460469231731687303715884105728)::hugeint)",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "integer overflow",
            "{sql}"
        );
    }
}

#[test]
fn narrow_columns_keep_width_and_reject_partial_writes() {
    let mut db = Session::default();
    db.execute(
        "create table t as select 1::tinyint as a, 1::smallint as b from range(0);
                insert into t values (-128,32767),(127,32767),(null,null)",
    )
    .unwrap();
    for sql in [
        "insert into t values (0,0),(128,0)",
        "update t set a=a+1",
        "update t set b=32768",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select min(a),max(b),sum(b),count(distinct a),count(*) from t")
            .unwrap()
            .rows,
        [vec![
            TinyInt(-128),
            SmallInt(32767),
            HugeInt(65534),
            BigInt(2),
            BigInt(3)
        ]]
    );
    assert_eq!(
        db.execute_one("select b,sum(a) from t group by b order by b")
            .unwrap()
            .rows,
        [vec![SmallInt(32767), HugeInt(-1)], vec![Null, Null]]
    );
}

#[test]
fn conditional_and_values_literals_adopt_narrow_widths() {
    let mut db = Session::default();
    for sql in [
        "select coalesce(127::tinyint, 0) + 1",
        "select if(true, 32767::smallint, 0) + 1",
        "select x+1 from (values (127::tinyint),(0)) t(x)",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "integer overflow",
            "{sql}"
        );
    }
    assert_eq!(
        db.execute_one("values (0, 0, 0::int), (1::tinyint, 1::smallint, 1::tinyint)")
            .unwrap()
            .rows,
        [vec![Int(0), Int(0), Int(0)], vec![Int(1), Int(1), Int(1)]]
    );
    assert_eq!(
        db.execute_one("select coalesce(1::tinyint, 128), if(false, 2::smallint, 3)")
            .unwrap()
            .rows,
        [vec![Int(1), SmallInt(3)]]
    );
}

#[test]
fn derived_columns_widen_before_arithmetic() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select x+1 from (values (127::tinyint),(1::smallint)) t(x)")
            .unwrap()
            .rows,
        [vec![SmallInt(128)], vec![SmallInt(2)]]
    );
    assert_eq!(
        db.execute_one("select x+1 from (select 32767::smallint union all select 1::int) t(x)")
            .unwrap()
            .rows,
        [vec![Int(32768)], vec![Int(2)]]
    );
    assert_eq!(
        db.execute_one(
            "select if(i=1,1::tinyint,2::smallint) from range(1::tinyint,3::smallint) t(i)"
        )
        .unwrap()
        .rows,
        [vec![SmallInt(1)], vec![SmallInt(2)]]
    );
}

#[test]
fn leading_literals_in_values_resolve_before_later_narrow_rows() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select x+1 from (values (0),(127::tinyint)) t(x)")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(128)]]
    );
    assert_eq!(
        db.execute_one("select x+1 from (values (null),(0),(32767::smallint)) t(x)")
            .unwrap()
            .rows,
        [vec![Null], vec![Int(1)], vec![Int(32768)]]
    );
    assert_eq!(
        db.execute_one("select coalesce(null,0,127::tinyint), coalesce(0,127::tinyint)")
            .unwrap()
            .rows,
        [vec![Int(0), TinyInt(0)]]
    );
}

#[test]
fn narrow_capture_indexes_widen_to_integer() {
    let mut db = Session::default();
    for ty in ["tinyint", "smallint"] {
        let result = db.execute_one(&format!("select regexp_extract('ab','(a)b',1::{ty}), regexp_extract_all('abab','(a)b',1::{ty})")).unwrap();
        let [Text(a), List(xs)] = &result.rows[0][..] else {
            panic!("expected text and list")
        };
        assert_eq!(a, "a");
        assert_eq!(xs.as_slice(), [Text("a".into()), Text("a".into())]);
        assert!(
            db.execute_one(&format!("select regexp_extract('a','(a)',10::{ty})"))
                .is_err()
        );
    }
}

#[test]
fn narrow_thread_counts_keep_the_setting_limits() {
    let mut db = Session::default();
    db.execute_one("set threads=1::tinyint+1").unwrap();
    assert!(db.execute_one("set threads=65::smallint").is_err());
    assert_eq!(
        db.execute_one("select current_setting('threads')")
            .unwrap()
            .rows,
        [vec![Int(2)]]
    );
    db.execute_one("set threads=3::smallint").unwrap();
}

#[test]
fn constant_minimum_negation_promotes_one_width() {
    // test/sql/optimizer/expression/test_negation_limits.test
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select -((-128)::tinyint), -((-32768)::smallint),
            -((-2147483648)::int), -((-9223372036854775808)::bigint),
            -((-64)::tinyint + (-64)::tinyint), -((-100)::tinyint)"
        )
        .unwrap()
        .rows,
        [vec![
            SmallInt(128),
            Int(32768),
            BigInt(2147483648),
            HugeInt(9223372036854775808),
            SmallInt(128),
            TinyInt(100)
        ]]
    );
}

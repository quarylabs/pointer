use pointer::{Session, Value::*};

#[test]
fn constant_integer_text_filters_prune_unused_scalar_projections() {
    let mut db = Session::default();
    for condition in ["(2 < '10') when true", "true when 2 < '10'"] {
        let sql = format!("select case {condition} then 1 else (values (1),(2)) end");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Int(1)]]);
    }
    for condition in ["2 <> '2'", "'10' < 2", "2 <> '02'::varchar"] {
        let sql = format!("select (select i from (values (1),(2)) t(i)) where {condition}");
        assert!(db.execute_one(&sql).unwrap().rows.is_empty());
    }
    assert!(
        db.execute_one("select (values (1),(2)) where 2 = '2'")
            .is_err()
    );
}

#[test]
fn comparisons_cast_string_literals_to_the_integer_operand() {
    let mut db = Session::default();
    db.execute("create table t(key int); insert into t values (1),(2),(3),(null)")
        .unwrap();
    assert_eq!(
        db.execute_one("select key from t where key <> '2'")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(3)]]
    );
    assert_eq!(
        db.execute_one(
            "select 2 < '10', '02' <= 2, '1.5' >= 2, 3 > '2e0',
             9007199254740993::bigint = '9007199254740992',
             '9223372036854775808' = 9223372036854775808::hugeint,
             null::int = 'bad', (null::int + 1) = 'bad', '2' <> null::bigint, '2' < '10',
             case when false then 1 = 'bad' else true end"
        )
        .unwrap()
        .rows,
        [vec![
            Bool(true),
            Bool(true),
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(true),
            Null,
            Null,
            Null,
            Bool(false),
            Bool(true)
        ]]
    );
    for sql in [
        "select 'bad' <> 2",
        "select 'bad' = null::int",
        "select (4 in (select key from t))::int = 'bad'",
        "select key < '2147483648' from t",
        "select 1::bigint = '9223372036854775808'",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn typed_varchar_can_compare_for_equality_but_not_order_with_integers() {
    let mut db = Session::default();
    db.execute("create table t(i int, s varchar); insert into t values (2,'02'), (1,null)")
        .unwrap();
    assert_eq!(
        db.execute_one("select i = s, s <> i, i = '02'::varchar from t")
            .unwrap()
            .rows,
        [
            vec![Bool(true), Bool(false), Bool(true)],
            vec![Null, Null, Bool(false)]
        ]
    );
    for sql in [
        "select 1 = 'bad'::varchar",
        "select '2'::varchar > 1",
        "select i <= s from t where false",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn integer_text_binding_precedes_constant_sum_folding() {
    let mut db = Session::default();
    let sql = "select 127::tinyint+1::tinyint > '127', '127' < 127::tinyint+1::tinyint";
    assert_eq!(
        db.execute_one(sql).unwrap().rows,
        [vec![Bool(true), Bool(true)]]
    );
}

#[test]
fn constant_addition_comparisons_match_duckdb() {
    let mut db = Session::default();
    for (ty, max) in [
        ("tinyint", i128::from(i8::MAX)),
        ("smallint", i128::from(i16::MAX)),
        ("integer", i128::from(i32::MAX)),
        ("bigint", i128::from(i64::MAX)),
        ("hugeint", i128::MAX),
    ] {
        let sum = format!("{max}::{ty}+1::{ty}");
        assert_eq!(
            db.execute_one(&format!(
                "select {sum}=0, {sum}<>0, 0<{sum}, {sum}>=0, {sum}<=0, {sum}>-1,
                 {sum}=NULL, NULL::{ty}<{sum}, NULL::{ty}+1=0, {max}::{ty}+0={max}"
            ))
            .unwrap()
            .rows,
            [vec![
                Bool(false),
                Bool(true),
                Bool(true),
                Bool(true),
                Bool(false),
                Bool(true),
                Null,
                Null,
                Null,
                Bool(true)
            ]],
            "{ty}"
        );
        assert_eq!(
            db.execute_one(&format!("select 1 where {sum}>0"))
                .unwrap()
                .rows,
            [vec![Int(1)]]
        );
        assert!(
            db.execute_one(&format!("select 1 where {sum}=0"))
                .unwrap()
                .rows
                .is_empty()
        );
        for expr in [&sum, &format!("{sum}<-2"), &format!("{sum}=0::double")] {
            assert_eq!(
                db.execute_one(&format!("select {expr}")).unwrap_err(),
                "integer overflow",
                "{expr}"
            );
        }
    }
}

#[test]
fn adjusted_addition_bounds_preserve_width_and_operand_order() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select 2147483647+1=-2, 1+2147483647<-2,
             (-2147483648)::int+(-1)=0, (-2147483648)::int+(-1)<-1,
             9223372036854775807+1=-2"
        )
        .unwrap()
        .rows,
        [vec![
            Bool(false),
            Bool(false),
            Bool(false),
            Bool(true),
            Bool(false)
        ]]
    );
    for sql in [
        "select 2147483647+1<>-2",
        "select (-2147483648)::int+(-1)<0",
        "select 170141183460469231731687303715884105727::hugeint+1=-2",
        "select 2147483647+1=0::bigint",
        "select 2147483647+1=NULL::bigint",
        "select 2147483647+1=2147483647+1",
        "select (2147483647+1)::bigint",
        "select 2147483647+1=x from (values (0)) t(x)",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "integer overflow",
            "{sql}"
        );
    }
}

#[test]
fn wide_keys_survive_series_constraints_and_distinct_aggregates() {
    let mut db = Session::default();
    db.execute(
        "create table t(i hugeint primary key);
         insert into t select * from generate_series(9007199254740992,9007199254740993)",
    )
    .unwrap();
    assert!(
        db.execute_one("insert into t values (9007199254740993)")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select count(distinct i), sum(distinct i), sum(distinct i > 0) from t")
            .unwrap()
            .rows,
        [vec![BigInt(2), HugeInt(18014398509481985), HugeInt(1)]]
    );
}

#[test]
fn minimum_remainder_matches_pinned_duckdb() {
    // test/sql/function/numeric/test_mod_min_negative_one.test
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select (-9223372036854775808)::bigint % (-1)::bigint,
            (-170141183460469231731687303715884105728)::hugeint % (-1)::hugeint"
        )
        .unwrap()
        .rows,
        [vec![BigInt(0), HugeInt(0)]]
    );
}

#[test]
fn signed_literals_casts_and_arithmetic_are_exact() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select -2147483648, 2147483648, -9223372036854775808, 9223372036854775808,
                -170141183460469231731687303715884105728,
                '9007199254740993'::bigint + 1, 1::hugeint + 9223372036854775807,
                9223372036854775807 // 2,
                abs(-2147483649), 9007199254740993 > 9007199254740992",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Int(i32::MIN),
            BigInt(2147483648),
            BigInt(i64::MIN),
            HugeInt(1 << 63),
            HugeInt(i128::MIN),
            BigInt(9007199254740994),
            HugeInt(1 << 63),
            BigInt(i64::MAX / 2),
            BigInt(2147483649),
            Bool(true)
        ]]
    );
    for sql in [
        "select 9223372036854775807 + 1",
        "select -9223372036854775808 // -1",
        "select abs(-170141183460469231731687303715884105728)",
        "select 170141183460469231731687303715884105727 * 2",
        "select sum(x) from (values (170141183460469231731687303715884105727), (1)) t(x)",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "integer overflow",
            "{sql}"
        );
    }
}

#[test]
fn aggregate_widths_survive_empty_inputs_and_writes() {
    let mut db = Session::default();
    db.execute("create table t as select count(*) as n, sum(i) as s, min(i) as m
                from range(0) r(i);
                insert into t values (2147483648,'170141183460469231731687303715884105727',9007199254740993)").unwrap();
    for sql in [
        "insert into t values (1,2,3),(9223372036854775808,2,3)",
        "update t set m=s",
        "select 2147483648::int",
        "select '9223372036854775808'::bigint",
        "select 9223372036854775808.0::bigint",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [
            vec![BigInt(0), Null, Null],
            vec![
                BigInt(2147483648),
                HugeInt(i128::MAX),
                BigInt(9007199254740993)
            ],
        ]
    );
}

#[test]
fn sums_widen_before_addition() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select sum(2147483647), sum(9223372036854775807), sum(i=0), sum(i::float)
         from range(2) r(i)"
        )
        .unwrap()
        .rows,
        [vec![
            HugeInt(4294967294),
            HugeInt(18446744073709551614),
            HugeInt(1),
            Real(1.)
        ]]
    );
    assert_eq!(
        db.execute_one("select sum(i),count(*),count(i) from range(1000000) r(i)")
            .unwrap()
            .rows,
        [vec![
            HugeInt(499999500000),
            BigInt(1000000),
            BigInt(1000000)
        ]]
    );
}

#[test]
fn mixed_integer_keys_group_and_sort_without_rounding() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select k, count(*), sum(v), min(v)
         from (values (9007199254740993, null), (9007199254740992,2147483647),
                      (9007199254740992::hugeint,1)) t(k,v)
         group by k order by k"
        )
        .unwrap()
        .rows,
        [
            vec![
                HugeInt(9007199254740992),
                BigInt(2),
                HugeInt(2147483648),
                Int(1)
            ],
            vec![HugeInt(9007199254740993), BigInt(1), Null, Null]
        ]
    );
    assert_eq!(
        db.execute_one("select x+1 from (select 2147483647 union all select 1::bigint) t(x)")
            .unwrap()
            .rows,
        [vec![BigInt(2147483648)], vec![BigInt(2)]]
    );
}

#[test]
fn range_distance_and_step_do_not_overflow_bigint() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select * from range(9223372036854775807,-9223372036854775808,-9223372036854775808)"
        )
        .unwrap()
        .rows,
        [vec![BigInt(i64::MAX)], vec![BigInt(-1)]]
    );
    assert_eq!(
        db.execute_one("select * from range(-9223372036854775808,9223372036854775807)")
            .unwrap_err(),
        "range limit"
    );
}

#[test]
fn mixed_columns_preserve_integer_writes_and_compare_at_one_width() {
    let mut db = Session::default();
    db.execute(
        "create table t(x bigint);
                insert into t values (9007199254740993), (1.5), (9223372036854775807)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [
            vec![BigInt(9007199254740993)],
            vec![BigInt(2)],
            vec![BigInt(i64::MAX)]
        ]
    );
    assert_eq!(
        db.execute_one(
            "select k,count(*) from
        (select x+1::bigint as k from (values (1),(1.0)) t(x)) q group by k"
        )
        .unwrap()
        .rows,
        [vec![Real(2.), BigInt(2)]]
    );
    assert_eq!(
        db.execute_one(
            "select x+9007199254740992 as k,i from
        (values (1,1),(0,2),(0.0,3)) t(x,i) order by k"
        )
        .unwrap()
        .rows,
        [
            vec![BigInt(9007199254740993), Int(1)],
            vec![BigInt(9007199254740992), Int(2)],
            vec![Real(9007199254740992.), Int(3)]
        ]
    );
}

#[test]
fn decimal_text_rounds_without_binary_floating_point() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select '9007199254740993.0'::bigint, '90071992547409935e-1'::hugeint,
          '-.5'::int, '1.23e+5'::bigint, '-170141183460469231731687303715884105728.4'::hugeint,
          '9223372036854775807.4'::bigint, '1e-9999'::int"
        )
        .unwrap()
        .rows,
        [vec![
            BigInt(9007199254740993),
            HugeInt(9007199254740994),
            Int(-1),
            BigInt(123000),
            HugeInt(i128::MIN),
            BigInt(i64::MAX),
            Int(0)
        ]]
    );
    for s in ["1e9999", "-.", "1.2.3", "1.e", "9223372036854775807.5"] {
        assert!(db.execute_one(&format!("select '{s}'::bigint")).is_err());
    }
}

#[test]
fn derived_double_filters_use_the_group_key_width() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select x,count(*) from (values (9007199254740993),(9007199254740992.0),
         (9007199254740993::hugeint)) t(x) where x=9007199254740992 group by x"
        )
        .unwrap()
        .rows,
        [vec![Real(9007199254740992.), BigInt(3)]]
    );
}

#[test]
fn distinct_uses_the_inferred_double_width() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select distinct x+9007199254740992 from (values (1),(0e0)) t(x)")
            .unwrap()
            .rows,
        [vec![Real(9007199254740992.)]]
    );
    assert_eq!(db.execute_one("select count(distinct x+9007199254740992), sum(distinct x+9007199254740992) from (values (1),(0e0)) t(x)").unwrap().rows, [vec![BigInt(1),Real(9007199254740992.)]]);
}

#[test]
fn ranking_uses_the_inferred_double_width() {
    let mut db = Session::default();
    assert_eq!(db.execute_one("select rank() over(order by x+9007199254740992),row_number() over(partition by x+9007199254740992) from (values (1),(0),(0e0)) t(x)").unwrap().rows, [vec![Int(1),Int(1)],vec![Int(1),Int(2)],vec![Int(1),Int(3)]]);
}

#[test]
fn distinct_preserves_wide_values_for_integer_destinations() {
    let mut db = Session::default();
    db.execute(
        "create table t(i bigint);
                insert into t select distinct x+9007199254740992 from (values (1),(2.0)) t(x)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select i from t order by i").unwrap().rows,
        [
            vec![BigInt(9007199254740993)],
            vec![BigInt(9007199254740994)]
        ]
    );
}

#[test]
fn mixed_union_keeps_distinct_integers_until_the_destination_cast() {
    let mut db = Session::default();
    db.execute(
        "create table t(i bigint);
         insert into t select * from (
             select distinct x+9007199254740992 from (values (1),(2.0)) t(x)
             union all select '3'
         ) u",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select i from t order by i").unwrap().rows,
        [
            vec![BigInt(3)],
            vec![BigInt(9007199254740993)],
            vec![BigInt(9007199254740994)]
        ]
    );
}

#[test]
fn folding_preserves_column_default_sql() {
    let mut db = Session::default();
    db.execute_one("create table t(b boolean default (1+2=3))")
        .unwrap();
    assert_eq!(
        db.execute_one("describe t").unwrap().rows[0][4],
        Text("((1 + 2) = 3)".into())
    );
}

#[test]
fn nested_sums_move_one_constant_at_a_time() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select (2147483647+1)+1<0, 1+(2147483647+1)<0, 0<(2147483647+1)+1")
            .unwrap()
            .rows,
        [vec![Bool(false), Bool(false), Bool(true)]]
    );
    assert_eq!(
        db.execute_one("select (2147483647+1)+1::bigint<0")
            .unwrap_err(),
        "integer overflow"
    );
}

#[test]
fn constant_conditional_bounds_distinguish_null_and_row_inputs() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select 2147483647+1=coalesce(0,1), 2147483647+1=if(true,0,1),
                      2147483647+1=nullif(0,0)"
        )
        .unwrap()
        .rows,
        [vec![Bool(false), Bool(false), Null]]
    );
    assert_eq!(
        db.execute_one("select 2147483647+1=coalesce(x,1) from (values (0)) t(x)")
            .unwrap_err(),
        "integer overflow"
    );
}

#[test]
fn null_bound_does_not_hide_invalid_arithmetic_types() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select 1+('bad'+1)::int=NULL").unwrap_err(),
        "expected number"
    );
    assert_eq!(
        db.execute_one("select 1+'bad'::int=NULL, 1+(2147483647+1)::int=NULL")
            .unwrap()
            .rows,
        [vec![Null, Null]]
    );
}

#[test]
fn volatile_addends_are_not_folded_during_binding() {
    let mut db = Session::default();
    db.execute("set threads=1; select setseed(0.42)").unwrap();
    let rows = db
        .execute_one("select 0+random()::int=1 from range(10)")
        .unwrap()
        .rows;
    assert_eq!(
        rows[6..],
        [
            vec![Bool(true)],
            vec![Bool(false)],
            vec![Bool(true)],
            vec![Bool(false)]
        ]
    );
}

#[test]
fn numeric_text_separators_respect_digit_runs_and_target_widths() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select '1_2', ' -2_147_483_648 '::int, '9_007_199_254_740_993'::bigint,
                '-170_141_183_460_469_231_731_687_303_715_884_105_728'::hugeint,
                '-1_2.5_0'::int, '1_2e1_0'::bigint, '1_2.1_2E1_0'::double,
                '1_2.5_0e-0_1'::float, '0xFF_FF'::int, '0B01_01'::int,
                '12345678901234567890_1'::double, '12345678901234569050_1'::double, NULL::int,
                '\x0b1_2\x0b'::int, '\x0b12\x0b'::double",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Text("1_2".into()),
            Int(i32::MIN),
            BigInt(9007199254740993),
            HugeInt(i128::MIN),
            Int(-13),
            BigInt(120000000000),
            Real(121200000000.0),
            Float(1.25),
            Int(65535),
            Int(5),
            Real(1.2345678901234568e21),
            Real(1.234567890123457e19),
            Null,
            Int(12),
            Real(12.0),
        ]]
    );
}

#[test]
fn malformed_numeric_separators_fail_without_partially_inserting() {
    let mut db = Session::default();
    for text in [
        "_12", "12_", "1__2", "-_12", "1_.2", "1._2", "1_e2", "1e_2", "1e+_2", "1e2_", "1_é",
        "0x_F", "0xF__F", "0b1_2", "0xF_F ", "-0b1_0",
    ] {
        for ty in ["int", "bigint", "hugeint", "float", "double"] {
            let sql = format!("select '{text}'::{ty}");
            assert_eq!(
                db.execute_one(&sql).unwrap_err(),
                "invalid numeric cast",
                "{sql}"
            );
        }
    }
    db.execute_one("create table nums(i int)").unwrap();
    db.execute_one("insert into nums values ('1_2')").unwrap();
    for text in ["1__2", "2_147_483_648", "0x8000_0000"] {
        assert!(
            db.execute_one(&format!("insert into nums values ('3_4'), ('{text}')"))
                .is_err()
        );
    }
    assert_eq!(
        db.execute_one("select i from nums").unwrap().rows,
        [vec![Int(12)]]
    );
}

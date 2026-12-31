use pointer::{Session, Value::*};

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
fn large_integer_join_matches_before_filtering() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select count(*), sum(a.k)
             from (select i%1000 as k from range(3000) t(i)) a
             join (select j::int as k, j=7 as keep from range(1000) t(j)) b
             on b.k=a.k where b.keep"
        )
        .unwrap()
        .rows,
        [vec![BigInt(3), HugeInt(21)]]
    );
    assert_eq!(
        db.execute_one(
            "select a.i, b.j
             from (select i, case when i=0 then null else i%1000 end as k from range(1002) t(i)) a
             join (select j, case when j=0 then null else j%1000 end as k from range(1003) t(j)) b
             using(k) where k=1 or k is null"
        )
        .unwrap()
        .rows,
        [
            vec![BigInt(1), BigInt(1)],
            vec![BigInt(1), BigInt(1001)],
            vec![BigInt(1001), BigInt(1)],
            vec![BigInt(1001), BigInt(1001)],
        ]
    );
}

#[test]
fn computed_integer_join_keys_keep_types_and_input_scope() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select count(*) from range(1001) t(i)
             join (select null as k from range(1000)) d on i=d.k+1"
        )
        .unwrap()
        .rows,
        [vec![BigInt(0)]]
    );
    assert_eq!(
        db.execute_one(
            "select count(*), sum(i)
             from range(1001) f(i) join range(1000) d(j) on f.i=d.j+1
             where j%20=1"
        )
        .unwrap()
        .rows,
        [vec![BigInt(50), HugeInt(24600)]]
    );
    assert_eq!(
        db.execute_one(
            "select count(*) from range(1000) f(i) join range(1001) d(j)
             on 1000-j=2*i"
        )
        .unwrap()
        .rows,
        [vec![BigInt(501)]]
    );
    assert_eq!(
        db.execute_one(
            "select count(*) from range(1001) t(i)
             join (select 2147483647 as k from range(1000)) d on i=d.k+1"
        )
        .unwrap_err(),
        "integer overflow"
    );
    assert_eq!(
        db.execute_one("select count(*) from range(1001) a(i) join range(1000) b(j) on i=i+j")
            .unwrap_err(),
        "cross product limit"
    );
}

#[test]
fn large_integer_join_bounds_duplicate_fanout_and_rejects_same_side_keys() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select count(*) from (select 1 as k from range(1001)) a
             join (select 1 as k from range(1000)) b using(k) where k=2"
        )
        .unwrap_err(),
        "join result limit"
    );
    assert_eq!(
        db.execute_one("select count(*) from range(1001) a(i) join range(1000) b(j) on i=i")
            .unwrap_err(),
        "cross product limit"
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

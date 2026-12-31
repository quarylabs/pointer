use pointer::{Session, Value::*};

#[test]
fn numeric_calls_preserve_integer_width_and_bind_on_empty_inputs() {
    let mut db = Session::default();
    let out = db.execute_one(
        "select bit_count(-1::tinyint), bit_count(-1::hugeint), typeof(bit_count(null::hugeint)),
                sign(-0.0), floor(9007199254740993), ceil(0.1::float), trunc(-1.5), +2").unwrap();
    assert_eq!(
        out.rows,
        [vec![
            TinyInt(8),
            SmallInt(128),
            Text("SMALLINT".into()),
            TinyInt(0),
            Real(9007199254740992.),
            Float(1.),
            Real(-1.),
            Int(2)
        ]]
    );
    for sql in [
        "select bit_count(1.5) from range(0)",
        "select sin(true) from range(0)",
        "select factorial(1,2)",
        "select pow(1)",
        "select +'x'",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn checked_combinatorics_and_divisors() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select 10!, factorial(0), binom(130,65), binom(2,4),
                gcd((-9223372036854775808)::bigint,-1), lcm(-6,4), lcm(0,0), binom(null,null)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            HugeInt(3628800),
            HugeInt(1),
            HugeInt(95067625827960698145584333020095113100),
            HugeInt(0),
            BigInt(1),
            BigInt(12),
            BigInt(0),
            Null
        ]]
    );
    for expr in [
        "factorial(-1)",
        "34!",
        "binom(-2,1)",
        "binom(131,65)",
        "binom(2147483647,1000000000)",
        "lcm(9223372036854775807,2)",
        "gcd((-9223372036854775808)::bigint,0)",
    ] {
        assert!(db.execute_one(&format!("select {expr}")).is_err(), "{expr}");
    }
}

#[test]
fn math_in_expressions() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select add(3,multiply(2,4)),divide(7,2),subtract(5,4),mod(-7,3),
                2^3^2, power(4,-1),even(-1.1),sqrt(9),cbrt(8),
                sin(0),cos(0),tan(0),atan(0),atan2(0,1),exp(0),pow(null,2)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Int(11),
            Int(3),
            Int(1),
            Int(-1),
            Real(64.),
            Real(0.25),
            Real(-2.),
            Real(3.),
            Real(2.),
            Real(0.),
            Real(1.),
            Real(0.),
            Real(0.),
            Real(0.),
            Real(1.),
            Null
        ]]
    );
}

#[test]
fn math_can_sort_by_unprojected_inputs_without_exposing_them() {
    let mut db = Session::default();
    db.execute_one("create table numbers(n double)").unwrap();
    db.execute_one("insert into numbers values (2.1),(-1.2),(null)")
        .unwrap();
    let out = db
        .execute_one("select floor(n) as f from numbers order by n desc nulls first limit 2")
        .unwrap();
    assert_eq!(out.names, ["f"]);
    assert_eq!(out.rows, [vec![Null], vec![Real(2.)]]);
    let out = db
        .execute_one("select -n as n from numbers order by n limit 1")
        .unwrap();
    assert_eq!(out.rows, [vec![Real(-2.1)]]);
    for sql in [
        "select sin(n) from numbers order by n,2",
        "select sin(n) from numbers union all select 2 order by n",
        "select count(*) from numbers order by n",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn default_ieee_math() {
    let out = Session::default()
        .execute_one("select sqrt(-1), even(5e-324), power(0,-1)")
        .unwrap();
    assert!(matches!(out.rows[0][0],Real(n) if n.is_nan()));
    assert_eq!(out.rows[0][1..], [Real(2.), Real(f64::INFINITY)]);
}

#[test]
fn integral_floor_and_ceiling_produce_double_columns() {
    let mut db = Session::default();
    db.execute_one("create table t as select floor(1) as f, ceiling(2) as c")
        .unwrap();
    db.execute_one("insert into t values (1.5,2.5)").unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows[1],
        [Real(1.5), Real(2.5)]
    );
}

#[test]
fn nan_sign_is_zero() {
    let out = Session::default()
        .execute_one("select sign(sqrt(-1)), sign('nan'::float)")
        .unwrap();
    assert_eq!(out.rows, [vec![TinyInt(0), TinyInt(0)]]);
}

#[test]
fn typeof_checks_group_keys_without_evaluating_its_argument() {
    let mut db = Session::default();
    db.execute_one("create table t(k int,v int)").unwrap();
    db.execute_one("insert into t values (1,2)").unwrap();
    assert!(
        db.execute_one("select typeof(v) from t group by k")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select typeof(k // 0) from t group by k")
            .unwrap()
            .rows,
        [vec![Text("INTEGER".into())]]
    );
}

#[test]
fn numeric_qualify_alias_and_hidden_sort_key_keep_distinct_slots() {
    let out = Session::default()
        .execute_one(
            "select floor(i) as f from range(4) t(i)
         qualify sign(f)=1 and row_number() over (order by i)<=3
         order by i desc limit 2",
        )
        .unwrap();
    assert_eq!(out.names, ["f"]);
    assert_eq!(out.rows, [vec![Real(2.)], vec![Real(1.)]]);
}

#[test]
fn describe_retains_numeric_defaults_and_typeof_handles_lists() {
    let mut db = Session::default();
    db.execute_one("create table d(x varchar default typeof(2), y int default 4!)")
        .unwrap();
    let rows = db.execute_one("describe d").unwrap().rows;
    assert_eq!(rows[0][4], Text("typeof(2)".into()));
    assert_eq!(rows[1][4], Text("factorial(4)".into()));
    let out = db
        .execute_one("select typeof(regexp_extract_all('a','a')), typeof(null)")
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Text("VARCHAR[]".into()), Text("\"NULL\"".into())]]
    );
}

#[test]
fn typeof_in_qualify_only_needs_the_alias_type() {
    let out = Session::default()
        .execute_one(
            "select factorial(-1) as bad from range(1)
         qualify typeof(bad)='HUGEINT' and row_number() over ()>1",
        )
        .unwrap();
    assert!(out.rows.is_empty());
}

#[test]
fn described_numeric_defaults_preserve_variable_width() {
    let mut db = Session::default();
    db.execute(
        "set variable n=(-1)::tinyint;
                create table d(x int default bit_count($n), y varchar default typeof($n))",
    )
    .unwrap();
    let rows = db.execute_one("describe d").unwrap().rows;
    let (Text(bits), Text(ty)) = (&rows[0][4], &rows[1][4]) else {
        panic!()
    };
    let out = db.execute_one(&format!("select {bits}, {ty}")).unwrap();
    assert_eq!(out.rows, [vec![TinyInt(8), Text("TINYINT".into())]]);
}

#[test]
fn exists_keeps_hidden_input_order_and_outer_aliases_without_evaluating_unused_calls() {
    let mut db = Session::default();
    let out = db.execute_one(
        "select exists(select factorial(-1) from range(3) t(i) order by i limit 1),
         exists((select floor(i) as n, factorial(-1) from range(3) t(i) order by i limit 1) order by n)"
    ).unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(true)]]);
    assert!(
        db.execute_one("select floor(i) from (values (1,2)) t(i,k) group by k")
            .is_err()
    );
}

#[test]
fn typeof_does_not_reserve_a_random_stream_or_make_an_alias_volatile() {
    let results = Session::default()
        .execute(
            "select setseed(0.5); select random(); select setseed(0.5);
         select typeof(random()) as t from range(1)
         qualify t='DOUBLE' and row_number() over ()=1;
         select random()",
        )
        .unwrap();
    assert_eq!(results[3].rows, [vec![Text("DOUBLE".into())]]);
    assert_eq!(results[1].rows, results[4].rows);
}

#[test]
fn hidden_order_after_star_does_not_materialize_unrelated_subqueries() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select exists(select a.*, (select 1 union all select 2)
         from range(1) a(i), range(1) b(j) order by j)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true)]]);
    assert!(
        db.execute_one(
            "select exists(select a.*, (select 1 union all select 2)
         from (values (1,2)) a(i,j) order by expr2)"
        )
        .unwrap_err()
        .contains("More than one row")
    );
}

#[test]
fn scalar_and_input_sort_keys_share_the_hidden_projection() {
    let mut db = Session::default();
    let out = db
        .execute_one("select floor(i) as f from range(4) t(i) order by i%2, i desc")
        .unwrap();
    assert_eq!(out.names, ["f"]);
    assert_eq!(
        out.rows,
        [
            vec![Real(2.)],
            vec![Real(0.)],
            vec![Real(3.)],
            vec![Real(1.)]
        ]
    );
    assert!(
        db.execute_one("select exists(select distinct 1 order by cast('bad' as int))")
            .is_err()
    );
}

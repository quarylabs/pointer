use pointer::{Session, Value::*};

#[test]
fn global_reductions_over_cartesian_factors() {
    let mut db = Session::default();
    let result = db
        .execute_one("select sum(a.i) as total, count(*) from range(5000) a(i), range(5000) b(i)")
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![HugeInt(62_487_500_000), BigInt(25_000_000)]]
    );
    assert_eq!(result.names[0], "total");
    assert_eq!(
        db.execute_one("select exists(select count(*), sum(i) from range(5000) a(i), range(5000) b(j) order by 2)").unwrap().rows,
        [vec![Bool(true)]]
    );
    assert_eq!(
        db.execute_one(
            "select sum(i), sum(v), count(v), avg(v), min(i), max(v), sum(n)
             from range(400000) a(i) cross join
             (values (0, -1, null), (1, null, null), (2, 3, null)) b(k,v,n)"
        )
        .unwrap()
        .rows,
        [vec![
            HugeInt(239_999_400_000),
            HugeInt(800_000),
            BigInt(800_000),
            Real(1.),
            BigInt(0),
            Int(3),
            Null
        ]]
    );
}

#[test]
fn cartesian_reductions_preserve_empty_inputs_and_wide_sums() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select sum(i), sum(j), count(*), count(j), max(j)
                        from range(0) a(i), range(10) b(j)"
        )
        .unwrap()
        .rows,
        [vec![Null, Null, BigInt(0), BigInt(0), Null]]
    );
    assert_eq!(
        db.execute_one("select sum(v) from range(3), (values (9223372036854775807::bigint)) b(v)")
            .unwrap()
            .rows,
        [vec![HugeInt(3 * i128::from(i64::MAX))]]
    );
}

#[test]
fn cartesian_fallback_keeps_binding_and_materialization_limits() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select sum(i) from range(4) a(i) join range(2) b(j) on i=j")
            .unwrap()
            .rows,
        [vec![HugeInt(1)]]
    );
    assert_eq!(
        db.execute_one("select n+1 from (select count(*) as n from range(2), range(3)) t")
            .unwrap()
            .rows,
        [vec![BigInt(7)]]
    );
    assert_eq!(
        db.execute_one("select sum(i), sum(i+j) from range(2) a(i), range(3) b(j)")
            .unwrap()
            .rows,
        [vec![HugeInt(3), HugeInt(9)]]
    );
    assert!(
        db.execute_one("select sum(i) from range(2) a(i), range(3) b(i)")
            .is_err()
    );
    for sql in [
        "select sum(i+j) from range(1001) a(i), range(1000) b(j)",
        "select sum(i) from range(1001) a(i), range(1000) b(j) where j=1",
        "select sum(i) filter (where j=1) from range(1001) a(i), range(1000) b(j)",
        "select sum(i) from range(1001) a(i), range(1000) b(j) group by j",
        "select sum(i) from range(1001) a(i) join range(1000) b(j) on i>j",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .to_string()
                .contains("cross product limit")
        );
    }
}

#[test]
fn sample_standard_deviation_skips_nulls_and_requires_two_observations() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select k, count(v), stddev_samp(v), stddev_samp(2*v)
             from (values (1,NULL),(2,1),(3,NULL),(4,7),(2,3),(3,5),
                          (2,NULL),(2,5),(4,7),(5,NULL)) t(k,v)
             group by k order by k",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Int(1), BigInt(0), Null, Null],
            vec![Int(2), BigInt(3), Real(2.), Real(4.)],
            vec![Int(3), BigInt(1), Null, Null],
            vec![Int(4), BigInt(2), Real(0.), Real(0.)],
            vec![Int(5), BigInt(0), Null, Null],
        ]
    );
    assert_eq!(
        db.execute_one("select count(*), stddev_samp(i), sum(i) from range(4) t(i) where i>100")
            .unwrap()
            .rows,
        [vec![BigInt(0), Null, Null]]
    );
    assert_eq!(
        db.execute_one("select stddev_samp(NULL), stddev_samp(42)")
            .unwrap()
            .rows,
        [vec![Null, Null]]
    );
    for ty in ["boolean", "varchar"] {
        assert!(
            db.execute_one(&format!(
                "select stddev_samp(cast(NULL as {ty})) where false"
            ))
            .is_err()
        );
    }
}

#[test]
fn sample_standard_deviation_uses_double_precision_centered_moments() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select stddev_samp(x::float), stddev_samp(x::hugeint),
                    stddev_samp(1000000000000.0 + (x-1)/10)
             from (values (1),(2),(3),(5)) t(x)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Real(1.707825127659933),
            Real(1.707825127659933),
            Real(0.17076464547573192),
        ]]
    );
}

#[test]
fn interleaved_groups_keep_separate_state_after_filtering() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select k, first(v), last(v), any_value(v), avg(v), product(v), max(v),
         bool_and(v>1), bool_or(v>1), string_agg(v, ':'), arg_min(v,n), arg_max(v,n)
         from (values (1,0,0),(1,NULL,1),(2,NULL,2),(3,5,3),(1,1,4),
                      (3,NULL,5),(1,3,6),(2,NULL,7)) t(k,v,n)
         where n>0 group by k order by k",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![
                Int(1),
                Null,
                Int(3),
                Int(1),
                Real(2.),
                Real(3.),
                Int(3),
                Bool(false),
                Bool(true),
                Text("1:3".into()),
                Int(1),
                Int(3)
            ],
            vec![
                Int(2),
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null
            ],
            vec![
                Int(3),
                Int(5),
                Null,
                Int(5),
                Real(5.),
                Real(5.),
                Int(5),
                Bool(true),
                Bool(true),
                Text("5".into()),
                Int(5),
                Int(5)
            ],
        ]
    );
}

#[test]
fn no_rows_and_all_nulls() {
    let mut db = Session::default();
    let sql = "select first(v), last(v), any_value(v), avg(v), product(v), max(v),
         bool_or(v=0), bool_and(v=0), string_agg(v), arg_min(v,1), arg_max(1,v)
         from (values (null::int)) t(v)";
    for suffix in ["", " where v=1"] {
        assert_eq!(
            db.execute_one(&format!("{sql}{suffix}")).unwrap().rows,
            [vec![Null; 11]]
        );
    }
    assert!(
        db.execute_one(&format!("{sql} where v=1 group by v"))
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn order_ties_null_keys_and_literal_delimiters() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select arbitrary(v), last(v), any_value(v), min_by(v,n), max_by(v,n),
         group_concat(v), string_agg(v,NULL), mean(n), product(n)
         from (values (NULL,0),('',NULL),('x',1),('y',1),('z',4),(NULL,9)) t(v,n)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Null,
            Null,
            Text(String::new()),
            Text("x".into()),
            Text("z".into()),
            Text(",x,y,z".into()),
            Null,
            Real(3.),
            Real(0.)
        ]]
    );
}

#[test]
fn validates_before_scanning_and_rejects_unsupported_modifiers() {
    let mut db = Session::default();
    for call in [
        "avg('x')",
        "bool_or(1)",
        "arg_max(i,missing)",
        "first(i order by missing)",
        "last(i order by i nulls)",
        "any_value(i order by i) filter (where missing)",
        "avg(i order by i)",
        "avg(distinct i)",
        "product()",
        "string_agg(i,i)",
        "last(*)",
    ] {
        assert!(
            db.execute_one(&format!("select {call} from range(0) t(i)"))
                .is_err(),
            "{call}"
        );
    }
}

#[test]
fn numeric_winners_use_the_declared_double_type() {
    let result = Session::default()
        .execute_one(
            "select first(i), last(i), any_value(i), arg_min(i,i), arg_max(i,i)
         from (values (1),(2::double),(3)) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Real(1.), Real(3.), Real(1.), Real(1.), Real(3.)]]
    );
}

#[test]
fn wide_integer_averages_round_after_division() {
    let result = Session::default()
        .execute_one(
            "select avg(i), avg(-i::hugeint), avg(i+2)
             from (values (9007199254740993),(0),(0)) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Real(3002399751580331.),
            Real(-3002399751580331.),
            Real(3002399751580333.)
        ]]
    );
}

#[test]
fn wide_integer_averages_preserve_precision_until_division() {
    let result = Session::default()
        .execute_one(
            "select avg(i), avg(i::hugeint), avg(i::double), count(distinct i), sum(i), arg_max(i,-i)
             from (values (9007199254740992),(1),(-9007199254740992)) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Real(1. / 3.),
            Real(1. / 3.),
            Real(0.),
            BigInt(3),
            HugeInt(1),
            BigInt(-9007199254740992)
        ]]
    );
}

#[test]
fn direct_integer_reductions_match_filtered_scan() {
    let mut db = Session::default();
    db.execute("create table numbers(i bigint); insert into numbers values (NULL), (-4), (9007199254740993), (4)").unwrap();
    let query = "select min(i), max(i), avg(i), count(*), count(i), sum(i) from numbers";
    for suffix in ["", " where i is null or i is not null"] {
        let result = db.execute_one(&format!("{query}{suffix}")).unwrap();
        assert_eq!(
            result.rows,
            [vec![
                BigInt(-4),
                BigInt(9007199254740993),
                Real(3002399751580331.),
                BigInt(4),
                BigInt(3),
                HugeInt(9007199254740993)
            ]]
        );
    }
    let nulls = db
        .execute_one(
            "select min(i), max(i), avg(i), count(*), count(i) from (values (null),(null)) t(i)",
        )
        .unwrap();
    assert_eq!(nulls.rows, [vec![Null, Null, Null, BigInt(2), BigInt(0)]]);
}

#[test]
fn positional_keys_are_independent_with_nulls_and_ties() {
    let result = Session::default()
        .execute_one(
            "select g, first(v order by k), last(v order by k),
         any_value(v order by k), first(v order by k desc nulls first),
         arbitrary(v order by k asc nulls last, n+1 desc), last(v)
         from (values (1,NULL,1,1),(2,8,NULL,1),(1,2,1,2),(2,9,NULL,2),
                      (1,3,NULL,3),(3,NULL,1,1),(1,4,NULL,4)) t(g,v,k,n)
         group by g order by g desc",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Int(3), Null, Null, Null, Null, Null, Null],
            vec![Int(2), Int(8), Int(8), Int(8), Int(8), Int(9), Int(9)],
            vec![Int(1), Null, Int(3), Int(2), Int(3), Int(2), Int(4)],
        ]
    );
}

#[test]
fn positional_filters_preserve_groups_even_when_no_rows_match() {
    let result = Session::default()
        .execute_one(
            "select g, first(cast(s as int) order by k desc) filter (where keep) as a,
         last(k order by cast(s as int)) filter (keep),
         any_value(k order by s) filter (where keep), first(k) filter (where keep)
         from (values (1,'9',7,false),(2,'2',1,true),(3,'8',4,NULL),
                      (1,'5',3,true),(2,'1',2,true)) t(g,s,k,keep)
         group by g order by g",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Int(1), Int(5), Int(3), Int(3), Int(3)],
            vec![Int(2), Int(1), Int(1), Int(2), Int(1)],
            vec![Int(3), Null, Null, Null, Null],
        ]
    );
}

#[test]
fn positional_filters_do_not_hide_argument_or_order_key_errors() {
    for aggregate in [
        "first(cast(s as int))",
        "first(cast(s as int) order by k)",
        "last(k order by cast(s as int))",
        "any_value(k order by cast(s as int))",
    ] {
        let sql = format!(
            "select {aggregate} filter (where keep)
             from (values ('bad',7,false),('5',3,true)) t(s,k,keep)"
        );
        assert_eq!(
            Session::default().execute_one(&sql).unwrap_err(),
            "invalid numeric cast",
            "{sql}"
        );
    }
}

#[test]
fn ordered_scalar_endpoints() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select first(v order by k desc), last(v order by k desc nulls first),
         any_value(v order by k desc nulls first)
         from (values (NULL,1),(3,2),(4,NULL),(5,2)) t(v,k)"
        )
        .unwrap()
        .rows,
        [vec![Int(3), Null, Int(4)]]
    );
    assert_eq!(db.execute_one(
        "select first(i order by i), last(i order by i), any_value(i order by i) from range(0) t(i)"
    ).unwrap().rows, [vec![Null,Null,Null]]);
}

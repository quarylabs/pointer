use pointer::{Session, Value::*};

#[test]
fn empty_and_unknown_inputs() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select null = any(select 1 where false), null = all(select 1 where false),
                null < any(select 1 limit 0), null >= all(select 1 limit 0),
                1 < any(select null), 1 >= all(select null),
                null <> any(select 1), null <> all(select 1)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Bool(false),
            Bool(true),
            Bool(false),
            Bool(true),
            Null,
            Null,
            Null,
            Null
        ]]
    );
}

#[test]
fn distinct_candidates_and_nulls() {
    let mut db = Session::default();
    db.execute("create table t(i integer); insert into t values (null),(1),(1),(2);")
        .unwrap();
    let result = db
        .execute_one(
            "select 1 = any(from t), 1 = all(from t), 1 <> any(from t), 1 <> all(from t),
                1 <> any(select i from t where i is null or i=1),
                1 = all(select i from t where i is null or i=1),
                1 = all(select i from t where i=1), 1 != any(select i from t where i=1)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(false),
            Null,
            Null,
            Bool(true),
            Bool(false)
        ]]
    );
}

#[test]
fn ordered_comparisons_after_limit() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select i, i < any(values (null),(3),(1)), i >= all(values (null),(3),(1)),
                i <= all(values (3),(1)), i > any(values (3),(1))
         from (values (1),(3),(4),(null)) t(i)
         where i+1 <= any(select j from (values (2),(4)) s(j) order by j desc limit 1)
         order by i",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Int(1), Bool(true), Bool(false), Bool(true), Bool(false)],
            vec![Int(3), Null, Null, Bool(false), Bool(true)]
        ]
    );
}

#[test]
fn bind_before_comparing() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select '2' = any(select 2), 2 < all(select 2.5), 'b' > any(select 'a')")
            .unwrap()
            .rows,
        [vec![Bool(true); 3]]
    );
    for sql in [
        "select 1 = any(select 1,2 where false)",
        "select 1 < all(select i, i) from (values (1)) t(i)",
        "select 1 = any(select missing.i) from (values (1)) t(i)",
        "select true = any(select 1::float)",
        "select 1::double < all(select true)",
        "select 1 = all(select '1')",
        "select 1 = any(1,2)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn correlated_filters_distinguish_empty_and_unknown() {
    let mut db = Session::default();
    db.execute("create table t(i integer); insert into t values (null),(1),(2);")
        .unwrap();
    let result = db
        .execute_one(
            "select i,
            i = any(select i from t where i=o.i),
            i <> all(select i from t where i=o.i),
            i = any(select i from t where i=o.i or i is null),
            i = all(select i from t where i=o.i or i is null),
            i <> any(select i from t where i<>o.i or i is null),
            i = all(select i from t where i<>o.i or i is null)
         from t o order by i nulls first",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Null, Bool(false), Bool(true), Null, Null, Null, Null],
            vec![
                Int(1),
                Bool(true),
                Bool(false),
                Bool(true),
                Null,
                Bool(true),
                Bool(false)
            ],
            vec![
                Int(2),
                Bool(true),
                Bool(false),
                Bool(true),
                Null,
                Bool(true),
                Bool(false)
            ]
        ]
    );
}

#[test]
fn correlated_projection_and_ordered_filters() {
    let mut db = Session::default();
    db.execute("create table t(i integer); insert into t values (1),(2),(3),(null);")
        .unwrap();
    let result = db
        .execute_one(
            "select i, i > all(select (i+o.i-1)/2 from t),
                i > all(select (i+o.i-1)/2 from t where i is not null),
                i < any(select i from t where i<>o.i),
                i <= all(select i from t where i<>o.i)
         from t o where i >= any(select i from t where i=o.i) order by i",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Int(1), Bool(false), Bool(false), Bool(true), Bool(true)],
            vec![Int(2), Bool(false), Bool(false), Bool(true), Bool(false)],
            vec![Int(3), Null, Bool(true), Bool(false), Bool(false)]
        ]
    );
    assert_eq!(
        db.execute_one("select 1 < all(select i) from (values (1)) t(i)")
            .unwrap()
            .rows,
        [vec![Bool(false)]]
    );
}

#[test]
fn aggregate_probes_reduce_each_scope_before_comparing() {
    let mut db = Session::default();
    db.execute("create table t(i integer); insert into t values (1),(2),(3),(null);")
        .unwrap();
    for (probe, expected) in [
        ("min(i)", false),
        ("sum(i)", true),
        ("(select sum(i)+sum(o.i) from t)", true),
    ] {
        let sql =
            format!("select {probe} > any(select i from t where i > min(o.i)) as answer from t o");
        let out = db.execute_one(&sql).unwrap();
        assert_eq!(out.names, ["answer"]);
        assert_eq!(out.rows, [vec![Bool(expected)]]);
    }

    // The local sum is 3, the filtered outer sum is 5, and the outer minimum is 2.
    let sql = "select (select sum(i)+sum(o.i) from t where i<3)
               = any(select i+5 from t where i>min(o.i)) from t o where i>1";
    assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Bool(true)]]);
}

#[test]
fn aggregate_probes_preserve_unknown_and_empty_quantifiers() {
    let mut db = Session::default();
    db.execute("create table t(i integer); insert into t values (1),(null);")
        .unwrap();
    for (quantifier, expected) in [("any", false), ("all", true)] {
        let sql = format!(
            "select sum(i) = {quantifier}(select i from t where i>min(o.i)) from t o where false"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Bool(expected)]]);
        let sql = format!(
            "select max(i) = {quantifier}(select i from t where i>min(o.i) or i is null) from t o"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Null]]);
    }
}

#[test]
fn aggregate_probes_do_not_lift_local_or_unbound_columns() {
    let mut db = Session::default();
    db.execute("create table t(i integer)").unwrap();
    for sql in [
        "select sum(i)>any(select i from t o where i>min(o.i)) from t o",
        "select sum(i)>any(select i from t where i>min(i)) from t o",
        "select sum(i)>any(select i from t where i>min(missing.i)) from t o",
        "select sum(i)>any(select i from t where i>o.i) from t o",
        "select (select sum(i)+sum(o.i) from t o)>any(select i from t) from t o",
        "select sum(i)>any(select i from t where i>min(o.i)) from t o group by i",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn exists_binds_but_skips_unused_aggregate_probes() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select exists(select sum(cast('x' as integer)) > any(select 1) from (values (1)) t(i))"
        )
        .unwrap()
        .rows,
        [vec![Bool(true)]]
    );
    assert!(
        db.execute_one("select exists(select sum(missing) > any(select 1))")
            .is_err()
    );
    assert!(
        db.execute_one("select exists(select sum(1) > any(select 1) where cast('x' as integer)>0)")
            .is_err()
    );
}

#[test]
fn parentheses_do_not_change_outer_aggregate_scope() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select sum(i)>any((select 3 where 3>min(o.i))) from (values (1)) o(i)")
            .unwrap()
            .rows,
        [vec![Bool(false)]]
    );
    assert_eq!(db.execute_one("select ((select sum(j)+sum(o.i) from (values (4)) t(j))) > all(((select 3 where 3>min(o.i)))) from (values (1)) o(i)").unwrap().rows, [vec![Bool(true)]]);
}

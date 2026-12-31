use pointer::{Session, Value::*};

#[test]
fn some_is_an_alias_for_any() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select false in (1 = SOME (select 2)), 2 <> some(select 1),
                1 < SoMe(values (null),(2)), 2 <= some(select 2),
                2 > some(values (2),(null)), null >= some(select 1 where false)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Bool(true),
            Bool(true),
            Bool(true),
            Bool(true),
            Null,
            Bool(false)
        ]]
    );
}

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
        "select 1 < all(select i) from (values (1)) t(i)",
        "select true = any(select 1::float)",
        "select 1::double < all(select true)",
        "select 1 = all(select '1')",
        "select 1 = any(1,2)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

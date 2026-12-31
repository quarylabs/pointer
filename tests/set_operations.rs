use pointer::{Session, Value::*};

#[test]
fn scoped_ctes_keep_set_operators_separate_from_recursive_steps() {
    let mut db = Session::default();
    for sql in [
        "with t(i) as (select 1 union select 2) (select i from t) except select 1",
        "with recursive t(i) as (select 1 union all select i+1 from t where i<3) select i from t intersect select 2",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [[Int(2)]]);
    }
    for op in ["union", "except", "intersect"] {
        let sql = format!(
            "with recursive t(i) as (select 1 {op} select i+1 from t where i<3) select * from t"
        );
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            "expected anchor UNION ALL recursive member"
        );
    }
}

#[test]
fn whole_row_equality_and_multiplicity() {
    let mut db = Session::default();
    let left = "values (1,null),(1,null),(1,null),(2,null),(1,3),(1,3)";
    let right = "values (1,null),(1,null),(1,3),(1,3),(1,3)";
    let a = vec![Int(1), Null];
    let b = vec![Int(2), Null];
    let c = vec![Int(1), Int(3)];
    for (op, expected) in [
        ("union distinct", vec![c.clone(), a.clone(), b.clone()]),
        ("except", vec![b.clone()]),
        ("except all", vec![a.clone(), b]),
        ("intersect distinct", vec![c.clone(), a.clone()]),
        ("intersect all", vec![c.clone(), c, a.clone(), a]),
    ] {
        let sql = format!("{left} {op} {right} order by all");
        assert_eq!(db.execute_one(&sql).unwrap().rows, expected, "{op}");
    }
}

#[test]
fn precedence_parentheses_and_branch_ordering() {
    let mut db = Session::default();
    for (sql, expected) in [
        (
            "select 1 union select 2 intersect select 3",
            vec![vec![Int(1)]],
        ),
        ("(select 1 union select 2) intersect select 3", vec![]),
        (
            "select 1 except select 1 union select 1",
            vec![vec![Int(1)]],
        ),
        (
            "select 1 union select 1 union all select 1",
            vec![vec![Int(1)]; 2],
        ),
        (
            "select 1 union all select 1 union select 1",
            vec![vec![Int(1)]],
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, expected, "{sql}");
    }
    let out = db
        .execute_one(
            "select 1 as x union (values (3),(2) order by 1 limit 1)
        intersect select 2 as y order by y desc limit 1",
        )
        .unwrap();
    assert_eq!(out.names, ["x"]);
    assert_eq!(out.rows, [vec![Int(2)]]);
    let out = db
        .execute_one("select 3 as x union (select 1 union select 2 as z) order by z limit 1")
        .unwrap();
    assert_eq!(out.names, ["x"]);
    assert_eq!(out.rows, [vec![Int(1)]]);
    for sql in [
        "select 9 as x, 1 union (select 3,4 union select 5,6 as x) order by x limit 1",
        "select 3 as a, 4 except select 2, 1 as a order by a",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Int(3), Int(4)]]);
    }
}

#[test]
fn common_types_before_comparison() {
    let mut db = Session::default();
    for (sql, expected) in [
        ("select 1 union select 1.0::double", Real(1.0)),
        ("select true intersect select 1", Int(1)),
        (
            "(select true union all select 2) intersect select 1",
            Int(1),
        ),
        ("select 1 intersect select '1'", Text("1".into())),
        (
            "values (1),(2.0::double) intersect select '1.0'",
            Text("1.0".into()),
        ),
        ("select 1 except select 2.0::double where false", Real(1.0)),
        ("select -0.0::double union select 0.0::double", Real(0.0)),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![expected]], "{sql}");
    }
    let out = db
        .execute_one("select 'NaN'::double intersect select 'NaN'::double")
        .unwrap();
    assert!(matches!(out.rows[0][0], Real(n) if n.is_nan()));
    for (inner, integer) in [
        ("select 1.5::double union select 87", "87"),
        ("(select 1.5::double union select 87)", "87.0"),
    ] {
        let sql = format!("{inner} union select 'text' order by 1");
        assert_eq!(
            db.execute_one(&sql).unwrap().rows[1],
            [Text(integer.into())]
        );
    }
}

#[test]
fn set_comparisons_preserve_wide_keys_and_branch_distinct() {
    let mut db = Session::default();
    for (sql, expected) in [
        (
            "select 9007199254740993::hugeint except select 9007199254740992::bigint",
            vec![vec![HugeInt(9007199254740993)]],
        ),
        (
            "select distinct i from (values (1),(1)) t(i) except all select 1",
            vec![],
        ),
        (
            "select 16777216::float intersect select 16777217::bigint",
            vec![vec![Float(16777216.0)]],
        ),
        (
            "select 18014399583223809::bigint except select 18014398509481984::float",
            vec![vec![Float(18014400656965632.0)]],
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, expected, "{sql}");
    }
}

#[test]
fn ordered_aggregates_and_membership_in_set_operands() {
    let mut db = Session::default();
    for (sql, expected) in [
        (
            "select first(i order by i desc) from range(4) t(i) where i in (select 2 union select 3) intersect select 3",
            BigInt(3),
        ),
        (
            "select 2 in ((select 1 union all select 2) except select 1)",
            Bool(true),
        ),
        (
            "select 1 in ((select true union all select 2) intersect select 1)",
            Bool(true),
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![expected]], "{sql}");
    }
}

#[test]
fn scalar_inputs_and_narrow_types_across_set_branches() {
    let mut db = Session::default();
    for (sql, expected) in [
        (
            "select 1::tinyint union select 2::smallint order by 1",
            vec![vec![SmallInt(1)], vec![SmallInt(2)]],
        ),
        (
            "select (select 1::tinyint intersect select 1::smallint)",
            vec![vec![SmallInt(1)]],
        ),
        (
            "select exists(select 1 except select 1)",
            vec![vec![Bool(false)]],
        ),
        (
            "select 1 union select coalesce((select null), i) from (values(2::smallint)) t(i) order by 1",
            vec![vec![Int(1)], vec![Int(2)]],
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, expected, "{sql}");
    }
}

#[test]
fn insert_distinguishes_columns_from_set_operands() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int);
        insert into t (select 2) union select 3;
        insert into t(i) ((values (1)) except select 4)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by 1").unwrap().rows,
        [vec![Int(1)], vec![Int(2)], vec![Int(3)]]
    );
}

#[test]
fn invalid_set_inputs_fail_before_limit_or_write() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    for sql in [
        "insert into t select 1 except select 1,2 where false",
        "select 1 intersect select 2,3 limit 0",
        "select 1 union distinct all select 2",
        "select 1 union (select 2",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
}

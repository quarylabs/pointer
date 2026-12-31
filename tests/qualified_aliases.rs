use pointer::{Session, Value::*};

#[test]
fn chained_quoted_aliases_and_input_order() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            r#"select a+1 as "MiXeD", "ALIAS".mixed*2 as y
               from (values (3),(1),(2)) t(a)
               where alias."Y" between 6 and 8 order by a"#,
        )
        .unwrap();
    assert_eq!(result.names.len(), 2);
    assert_eq!(result.rows, [vec![Int(3), Int(6)], vec![Int(4), Int(8)]]);
    assert_eq!(
        db.execute_one(
            r#"select a as "a.b" from (values (2),(1),(null)) t(a)
               order by alias."A.B" desc nulls first limit 2"#,
        )
        .unwrap()
        .rows,
        [vec![Null], vec![Int(2)]]
    );
    assert_eq!(
        db.execute_one(
            r#"select row_number() over() as "Foo" from range(2) order by alias.foo desc"#
        )
        .unwrap()
        .rows,
        [vec![Int(2)], vec![Int(1)]]
    );
}

#[test]
fn where_prefers_real_columns_but_order_prefers_output() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select -x as x, alias.x as original from (values (1),(2),(-3)) alias(x)
             where alias.x>0 order by alias.x",
        )
        .unwrap()
        .rows,
        [vec![Int(-2), Int(2)], vec![Int(-1), Int(1)]]
    );
    assert_eq!(
        db.execute_one(
            "select -x as y from (values (2),(1)) alias(x)
             where alias.y<0 order by alias.x",
        )
        .unwrap()
        .rows,
        [vec![Int(-1)], vec![Int(-2)]]
    );
    assert_eq!(
        db.execute_one(
            "select x as a, -x as a from (values (1),(2)) t(x)
             where alias.a<0 order by alias.a",
        )
        .unwrap()
        .rows,
        [vec![Int(2), Int(-2)], vec![Int(1), Int(-1)]]
    );
}

#[test]
fn reject_unknown_forward_and_cyclic_references() {
    for sql in [
        "select alias.x as x",
        "select 1 as x, alias.x as y, 2 as x",
        "select alias.y as x, alias.x as y",
        "select x from (values (1)) t(x) where alias.x=1",
        "select x as y from (values (1)) t(x) order by alias.x",
        "select 1 as x where other.x=1",
        "select count(*) as n from range(3) where alias.n>0",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn volatile_output_is_sorted_once_and_never_expanded() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.42)").unwrap();
    for sql in [
        "select abs(random()) as r where alias.r>0",
        "select random() as r, alias.r as s",
        "select setseed(1) as r where alias.r is null",
    ] {
        assert!(db.execute_one(sql).unwrap_err().contains("side effects"));
    }
    assert_eq!(
        db.execute_one("select random() as r from range(3) order by alias.r")
            .unwrap()
            .rows,
        [
            vec![Real(0.6039073183711521)],
            vec![Real(0.6736244023239688)],
            vec![Real(0.747204143391125)],
        ]
    );
}

#[test]
fn bound_repeated_alias_expansion() {
    let mut sql = String::from("select 1 as x0");
    for i in 0..30 {
        sql.push_str(&format!(", alias.x{i}+alias.x{i} as x{}", i + 1));
    }
    assert!(
        Session::default()
            .execute_one(&sql)
            .unwrap_err()
            .contains("expansion limit")
    );
}

#[test]
fn explicit_alias_wins_over_later_input_names() {
    for sql in [
        "select -x as x,x from (values (1),(2)) t(x) order by alias.x limit 1",
        "select distinct -x as x,* from (values (1),(2)) t(x) order by alias.x limit 1",
    ] {
        assert_eq!(
            Session::default().execute_one(sql).unwrap().rows,
            [vec![Int(-2), Int(2)]]
        );
    }
}

#[test]
fn filter_alias_keeps_short_circuiting() {
    let result = Session::default().execute_one("select s!='bad' and cast(s as int)>0 as keep from (values ('bad'),('2')) t(s) where alias.keep").unwrap();
    assert_eq!(result.rows, [vec![Bool(true)]]);
}

#[test]
fn alias_preserves_literal_coercion() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select '1' as x, 1 in [alias.x,2] from range(1) where alias.x in (select 1)"
        )
        .unwrap()
        .rows,
        [vec![Text("1".into()), Bool(true)]]
    );
    db.execute_one("select '0.42' as x, setseed(alias.x)")
        .unwrap();
    assert!(
        db.execute_one("select cast('0.42' as varchar) as x, setseed(alias.x)")
            .is_err()
    );
}

#[test]
fn aliased_integer_literals_adopt_the_operand_width() {
    let mut db = Session::default();
    assert!(
        db.execute_one("select 1 as x, 127::tinyint+alias.x as y")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select 1::int as x, 127::tinyint+alias.x as y")
            .unwrap()
            .rows,
        [vec![Int(1), Int(128)]]
    );
}

#[test]
fn subquery_aliases_in_exists_preserve_live_inputs() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select exists(select (select 1) as x where alias.x=1),
            exists(select 1 in (select 1) as x where alias.x),
            exists(select cast('bad' as int), (select 2) as x order by alias.x)"
        )
        .unwrap()
        .rows,
        [vec![Bool(true), Bool(true), Bool(true)]]
    );
    for sql in [
        "select (select 1) as x, alias.x",
        "select 1 in (select 1) as x, alias.x",
        "select exists(select (select 1 union all select 2) as x order by alias.x)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn exists_skips_shadowed_subqueries() {
    let mut db = Session::default();
    for sql in [
        "select exists(select (select 1 union all select 2) as x, 1 as x where alias.x=1)",
        "select exists(select (select 1 union all select 2) as x, 1 as x order by alias.x)",
        "select exists(select (select 1 union all select 2) as x from (select 1 as x) alias where alias.x=1)",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap().rows,
            [vec![Bool(true)]],
            "{sql}"
        );
    }
}

#[test]
fn exists_prunes_derived_rows_only_for_source_independent_aliases() {
    let mut db = Session::default();
    for (sql, expected) in [
        (
            "select exists(select 1 as x from (select cast('bad' as int)) t where alias.x=1)",
            true,
        ),
        (
            "select exists(select 1 as x, alias.x+1 as y from (select cast('bad' as int)) t where alias.y=1)",
            false,
        ),
        (
            "select exists(select 1 as x from (select 2 as x) alias where alias.x=2)",
            true,
        ),
        (
            "select exists(select a as x, alias.x+1 as y from (select 2 as a) t where alias.y=3)",
            true,
        ),
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap().rows,
            [vec![Bool(expected)]],
            "{sql}"
        );
    }
}

#[test]
fn volatile_scalar_aliases_are_not_filter_inputs() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.42)").unwrap();
    for sql in [
        "select exists(select (select random()) as x where alias.x > (select random()))",
        "select (select random()) as x where alias.x>0",
        "select exists(select random()) as x where alias.x",
        "select exists(select 1 where random()>0) as x where alias.x",
        "select (select 1 where random()>0) as x where alias.x=1",
        "select exists(select (select random()) as x where alias.x>0 order by alias.x)",
    ] {
        assert!(
            db.execute_one(sql).unwrap_err().contains("side effects"),
            "{sql}"
        );
    }
    assert_eq!(db.execute_one("select exists(select (select random()) as x from (select 1 as x) alias where alias.x>0)").unwrap().rows, [vec![Bool(true)]]);
}

#[test]
fn scalar_sort_keys_and_hidden_inputs_have_separate_slots() {
    let mut db = Session::default();
    for (keys, expected) in [
        ("b, -alias.x", [3, 1, 2]),
        ("-alias.x, b", [3, 2, 1]),
        ("b, a+1, alias.x", [1, 3, 2]),
    ] {
        let sql = format!(
            "select a as x from (values (3,1),(2,2),(1,1)) t(a,b)
            where alias.x>0 order by {keys}"
        );
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            expected.map(|x| vec![Int(x)])
        );
    }
}

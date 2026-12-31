use pointer::{Session, Value::*};

#[test]
fn grouped_order_keeps_the_key_out_of_the_result() {
    let mut db = Session::default();
    let source = "from (values (2),(1),(2),(null),(null),(null)) t(k) group by k";
    let counts = db
        .execute_one(&format!(
            "select count(*) as n {source} order by k desc nulls first, k, 1"
        ))
        .unwrap();
    assert_eq!(counts.names, ["n"]);
    assert_eq!(
        counts.rows,
        [vec![BigInt(3)], vec![BigInt(2)], vec![BigInt(1)]]
    );
    let page = db
        .execute_one(&format!(
            "select * from (select count(*) as n {source} order by k limit 1 offset 1) p"
        ))
        .unwrap();
    assert_eq!(page.names, ["n"]);
    assert_eq!(page.rows, [vec![BigInt(2)]]);
    let exists = db
        .execute_one(&format!(
            "select exists(select count(*) {source} order by k limit 1 offset 2)"
        ))
        .unwrap();
    assert_eq!(exists.rows, [vec![Bool(true)]]);
}

#[test]
fn grouped_order_respects_output_aliases_and_distinct() {
    let mut db = Session::default();
    let source = "from (values (2),(1),(1),(3)) t(k) group by k";
    let counts = db
        .execute_one(&format!("select count(*) as k {source} order by k"))
        .unwrap();
    assert_eq!(
        counts.rows,
        [vec![BigInt(1)], vec![BigInt(1)], vec![BigInt(2)]]
    );
    let distinct = db
        .execute_one(&format!("select distinct count(*) {source} order by k"))
        .unwrap();
    assert_eq!(distinct.rows, [vec![BigInt(2)], vec![BigInt(1)]]);
}

#[test]
fn grouped_order_rejects_non_keys_even_without_rows() {
    let mut db = Session::default();
    let sql = "select count(*) from (values (1,2)) t(k,x) where false group by k";
    for order in ["x", "k, x", "missing", "k, 2"] {
        assert!(
            db.execute_one(&format!("{sql} order by {order}")).is_err(),
            "{order}"
        );
    }
    assert!(
        db.execute_one(&format!("{sql} union all select 1 order by k"))
            .is_err()
    );
}

#[test]
fn text_grouping_keeps_first_occurrences_and_preserves_source() {
    let mut db = Session::default();
    db.execute(
        "create table labels as select case when i%2=0 then null
             else concat('item-', i//4) end as v from range(48) t(i);
         create table keys as select * from labels group by v;",
    )
    .unwrap();
    for (table, count, nonnull) in [("labels", 48, 24), ("keys", 13, 12)] {
        let out = db
            .execute_one(&format!(
                "select min(v), max(v), count(*), count(v), count(distinct v) from {table}"
            ))
            .unwrap();
        assert_eq!(
            out.rows,
            [vec![
                Text("item-0".into()),
                Text("item-9".into()),
                BigInt(count),
                BigInt(nonnull),
                BigInt(12)
            ]]
        );
    }
    assert_eq!(
        db.execute_one("select * from keys limit 2").unwrap().rows,
        [vec![Null], vec![Text("item-0".into())]]
    );
}

#[test]
fn distinct_sets_are_per_expression_and_group() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select concat('g', k), max(v), count(distinct v), count(distinct v%2)
         from (values (1,3),(2,3),(1,3),(3,null),(2,5),(1,2),(1,8)) t(k,v)
         where v is null group by k",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Text("g3".into()), Null, BigInt(0), BigInt(0)]]);
    let rows = db
        .execute_one(
            "select concat('g', k), max(v), count(distinct v), count(distinct v%2)
         from (values (1,3),(2,3),(1,3),(3,null),(2,5),(1,2),(1,8)) t(k,v)
         where v<8 group by k order by 1",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Text("g1".into()), Int(3), BigInt(2), BigInt(2)],
            vec![Text("g2".into()), Int(5), BigInt(2), BigInt(1)]
        ]
    );
    assert_eq!(
        db.execute_one("select max(i), count(distinct i) from range(0) t(i)")
            .unwrap()
            .rows,
        [vec![Null, BigInt(0)]]
    );
}

#[test]
fn concat_skips_nulls_and_binds_arguments() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select concat(null,null), concat('a',null,concat(true, -2))")
            .unwrap()
            .rows,
        [vec![Text(String::new()), Text("atrue-2".into())]]
    );
    for sql in [
        "select concat()",
        "select concat('x', missing)",
        "select concat(i) from range(2) t(i) group by missing",
        "select concat(v) from (values (1,2)) t(k,v) group by k",
        "select max(unknown) from range(0)",
        "select count(distinct *)",
        "select count(distinct 1,2)",
        "select count(distinct missing) from range(0)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn concat_default_keeps_expression_and_evaluates_on_insert() {
    let mut db = Session::default();
    db.execute(
        "create table labels(id int, v varchar default concat('a', null, 2));
         insert into labels(id) values (1);",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("describe labels").unwrap().rows[1][4],
        Text("concat('a', NULL, 2)".into())
    );
    assert_eq!(
        db.execute_one("select v from labels").unwrap().rows,
        [vec![Text("a2".into())]]
    );
}

#[test]
fn distinct_compares_numeric_keys_at_the_bound_width() {
    let mut db = Session::default();
    assert_eq!(db.execute_one(
        "select max(i), count(distinct i) from (values (9007199254740992), (9007199254740993), (9007199254740992::hugeint)) t(i)"
    ).unwrap().rows, [vec![HugeInt(9007199254740993), BigInt(2)]]);
    assert_eq!(
        db.execute_one("select count(distinct i) from (values (0),(-0.0),(1),(1.0),(null)) t(i)")
            .unwrap()
            .rows,
        [vec![BigInt(2)]]
    );
}

#[test]
fn text_grouping_handles_unordered_keys_and_interleaved_nulls() {
    let mut db = Session::default();
    db.execute(
        "create table t(v varchar);
                insert into t values ('z'),(null),('aa'),('z'),(''),(null),('aa');",
    )
    .unwrap();
    let expected = [
        vec![Text("z".into())],
        vec![Null],
        vec![Text("aa".into())],
        vec![Text(String::new())],
    ];
    for sql in [
        "select * from t group by v",
        "select * from (select * from t) d group by v",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, expected);
    }
    assert_eq!(
        db.execute_one("select count(distinct v), min(v), max(v) from t")
            .unwrap()
            .rows,
        [vec![BigInt(3), Text(String::new()), Text("z".into())]]
    );
}

#[test]
fn direct_reductions_match_row_evaluation() {
    let mut db = Session::default();
    db.execute("create table t(i bigint, v varchar)").unwrap();
    for sql in [
        "insert into t values (null,null)",
        "insert into t values (9223372036854775807,'a'),(1,null),(-1,'a'),(1,'zz')",
        "insert into t values (1,'b')",
    ] {
        db.execute_one(sql).unwrap();
        let query = "select count(*), sum(i), count(i), min(v), max(v), count(distinct v) from t";
        assert_eq!(
            db.execute_one(query).unwrap().rows,
            db.execute_one(&format!("{query} where true")).unwrap().rows
        );
    }
}

#[test]
fn maximum_keeps_the_bound_double_width_for_downstream_arithmetic() {
    let mut db = Session::default();
    for group in ["", "group by k"] {
        let sql = format!(
            "select x // 2 from (select max(v) as x from (values (0,1.5),(0,5)) t(k,v) {group})"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Real(2.5)]]);
    }
}

#[test]
fn integer_predicates_and_concat_preserve_width_nulls_and_errors() {
    let mut db = Session::default();
    db.execute("create table t(i bigint); insert into t values (-7),(null),(9);")
        .unwrap();
    assert_eq!(
        db.execute_one("select concat('x', (i+1)//2, i%null) from t where i%3 <> 0")
            .unwrap()
            .rows,
        [vec![Text("x-3".into())]]
    );
    for sql in [
        "select concat(i//0) from t",
        "select concat(i%0) from t",
        "select i from t where i+9223372036854775807 > 0",
        "select concat(2147483647+1) from t",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

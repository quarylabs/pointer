use Value::Null;
use pointer::{Session, Value};

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn explain_binds_integer_scans_without_generating_rows() {
    let mut db = Session::default();
    db.execute_one("set variable stop = 1000000").unwrap();
    for (query, estimate) in [
        ("from range(1::tinyint, 8::smallint, 2::tinyint)", "~4 rows"),
        ("from range(case when true then 3 else 5 end)", "~3 rows"),
        ("from range(-1)", "~0 rows"),
        ("from generate_series(0)", "~1 row"),
        ("from range(1, 5, 2)", "~2 rows"),
        ("from generate_series(1, 5, 2)", "~3 rows"),
        ("from range(9, -2, -3)", "~4 rows"),
        ("from generate_series(9, -2, -3)", "~4 rows"),
        ("from generate_series(NULL, 4, -1)", "~0 rows"),
        ("from range(4, 1, 2)", "~1 row"),
        ("from range(1, 2, 0)", "~1 row"),
        (
            "from range(9007199254740993)",
            "~9,007,199,254,740,992 rows",
        ),
        (
            "from range(9007199254740995)",
            "~9,007,199,254,740,995 rows",
        ),
        (
            "select t.* from range(getvariable('stop') + 1) t(i)",
            "~1,000,001 rows",
        ),
        (
            "select * from generate_series(9223372036854775807)",
            "~9,223,372,036,854,775,808 rows",
        ),
    ] {
        let output = db.execute_one(&format!("explain {query}")).unwrap();
        assert_eq!(output.names, ["explain_key", "explain_value"]);
        assert_eq!(output.rows.len(), 1);
        let [key, Value::Text(plan)] = output.rows[0].as_slice() else {
            panic!("{query}")
        };
        assert_eq!(key, &text("physical_plan"));
        let function = if query.contains("generate_series") {
            "GENERATE_SERIES"
        } else {
            "RANGE"
        };
        assert!(plan.contains(&format!("Function: {function} ")), "{plan}");
        assert!(plan.contains(&format!("{estimate} ")), "{plan}");
    }
    assert!(db.execute_one("from range(1000001)").is_err());
    assert!(db.execute_one("from range(1, 2, 0)").is_err());
    assert!(
        db.execute_one("from range(4, 1, 2)")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn explain_does_not_drop_unsupported_operators_or_invalid_bindings() {
    let mut db = Session::default();
    for query in [
        "from range(missing)",
        "from range(3) r(x,y)",
        "select x.* from range(3) r",
        "select count(*) from range(3)",
        "from range(3), range(4)",
        "from range(3) union all from range(4)",
    ] {
        assert!(
            db.execute_one(&format!("explain {query}")).is_err(),
            "{query}"
        );
    }
}

#[test]
fn described_defaults_preserve_integer_casts_before_folding() {
    let mut db = Session::default();
    db.execute_one("create table a(i bigint default 2147483647::bigint + 1)")
        .unwrap();
    let default = &db.execute_one("describe a").unwrap().rows[0][4];
    assert_eq!(*default, text("(CAST(2147483647 AS BIGINT) + 1)"));
    db.execute_one(&format!("create table b(i bigint default {default})"))
        .unwrap();
}

#[test]
fn restart_preserves_committed_spelling_and_default_expressions() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(Id int primary key, Flag bool default 4 not between 1 and 2 + 1);
         alter table t rename to MixedCase;
         alter table MixedCase rename column Id to ItemId;
         insert into MixedCase(ItemId) values (1)",
    )
    .unwrap();
    let before = db.execute_one("describe mixedcase").unwrap().rows;
    db.execute("begin; alter table mixedcase alter flag drop default")
        .unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("show tables").unwrap().rows,
        [vec![text("MixedCase")]]
    );
    assert_eq!(db.execute_one("describe mixedcase").unwrap().rows, before);
    db.execute_one("insert into mixedcase(itemid) values (2)")
        .unwrap();
    assert_eq!(
        db.execute_one("select flag from mixedcase").unwrap().rows,
        [vec![Value::Bool(true)], vec![Value::Bool(true)]]
    );
    assert!(
        db.execute_one("insert into mixedcase(itemid) values (1)")
            .is_err()
    );
}

#[test]
fn visibility_follows_local_ddl_and_connection_snapshots() {
    let mut a = Session::default();
    let mut b = a.connect();
    let empty = a.execute_one("show tables").unwrap();
    assert_eq!(empty.names, ["name"]);
    assert!(empty.rows.is_empty());
    a.execute(
        "create table z(i int); begin; alter table z rename to Beta;
               create table alpha(i int); alter table Beta add Flag bool",
    )
    .unwrap();
    b.execute_one("begin").unwrap();
    assert_eq!(
        a.execute_one("SHOW TABLES").unwrap().rows,
        [vec![text("Beta")], vec![text("alpha")]]
    );
    assert_eq!(a.execute_one("describe beta").unwrap().rows.len(), 2);
    a.execute_one("commit").unwrap();
    assert_eq!(
        b.execute_one("show tables").unwrap().rows,
        [vec![text("z")]]
    );
    assert_eq!(b.execute_one("describe z").unwrap().rows.len(), 1);
    b.execute("commit; begin; drop table alpha; alter table beta drop column flag")
        .unwrap();
    assert_eq!(
        b.execute_one("show tables").unwrap().rows,
        [vec![text("Beta")]]
    );
    b.execute_one("rollback").unwrap();
    assert_eq!(b.execute_one("describe tables").unwrap().rows.len(), 2);
    assert_eq!(b.execute_one("desc beta").unwrap().rows.len(), 2);
}

#[test]
fn describes_declared_columns_without_reading_rows() {
    let mut db = Session::default();
    db.execute_one(r#"create table "Odd.Name" ("Id" int, b integer, s text unique default 'it''s', f real not null, d double default null, primary key("id",b))"#).unwrap();
    let out = db.execute_one(r#"describe main."odd.name""#).unwrap();
    assert_eq!(
        out.names,
        [
            "column_name",
            "column_type",
            "null",
            "key",
            "default",
            "extra"
        ]
    );
    assert_eq!(
        out.rows,
        [
            vec![
                text("Id"),
                text("INTEGER"),
                text("NO"),
                text("PRI"),
                Null,
                Null
            ],
            vec![
                text("b"),
                text("INTEGER"),
                text("NO"),
                text("PRI"),
                Null,
                Null
            ],
            vec![
                text("s"),
                text("VARCHAR"),
                text("YES"),
                text("UNI"),
                text("'it''s'"),
                Null
            ],
            vec![text("f"), text("FLOAT"), text("NO"), Null, Null, Null],
            vec![
                text("d"),
                text("DOUBLE"),
                text("YES"),
                Null,
                text("NULL"),
                Null
            ],
        ]
    );
}

#[test]
fn alterations_keep_metadata_aligned_and_queryable() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int, b int default 2, c int);
                alter table t drop a; alter table t rename b to Cost;
                alter table t alter cost type double;
                alter table t alter cost set default 1+2;
                alter table t add Enabled boolean;
                alter table t add primary key(c)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("show t").unwrap().rows,
        [
            vec![
                text("Cost"),
                text("DOUBLE"),
                text("YES"),
                Null,
                text("(1 + 2)"),
                Null
            ],
            vec![
                text("c"),
                text("INTEGER"),
                text("NO"),
                text("PRI"),
                Null,
                Null
            ],
            vec![
                text("Enabled"),
                text("BOOLEAN"),
                text("YES"),
                Null,
                Null,
                Null
            ],
        ]
    );
    db.execute(
        "alter table t alter cost drop default; create table copy_t as select cost as Price from t",
    )
    .unwrap();
    assert_eq!(db.execute_one("describe t").unwrap().rows[0][4], Null);
    assert_eq!(
        db.execute_one("select column_name, column_type from (describe copy_t)")
            .unwrap()
            .rows,
        [vec![text("Price"), text("DOUBLE")]]
    );
    assert_eq!(
        db.execute_one("select name from (show tables) order by name limit 1")
            .unwrap()
            .rows,
        [vec![text("copy_t")]]
    );
}

#[test]
fn missing_relations_are_errors_not_empty_results() {
    let mut db = Session::default();
    db.execute("create table t(i int); drop table t").unwrap();
    assert!(
        db.execute_one("describe t")
            .unwrap_err()
            .contains("Table with name t does not exist")
    );
    assert!(db.execute_one("show tables limit 1").is_err());
    assert!(db.execute_one("describe").is_err());
}

#[test]
fn copied_columns_preserve_spelling_without_changing_bindings() {
    let mut db = Session::default();
    db.execute(
        "create table src(Mixed int, Other text);
                create table dst as select * from src;
                create table projected as select mixed, other as Renamed from dst;
                select MIXED, renamed from projected",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select column_name from (describe projected)")
            .unwrap()
            .rows,
        [vec![text("Mixed")], vec![text("Renamed")]]
    );
}

#[test]
fn defaults_remain_valid_expressions() {
    let mut db = Session::default();
    db.execute_one("create table src(n int default -(-1), b bool default true)")
        .unwrap();
    let rows = db.execute_one("describe src").unwrap().rows;
    let sql = format!(
        "create table dst(i int, n int default {}, b bool default {})",
        rows[0][4], rows[1][4]
    );
    db.execute_one(&sql).unwrap();
    db.execute_one("insert into dst(i) values (0)").unwrap();
    assert_eq!(
        db.execute_one("select n,b from dst").unwrap().rows,
        [vec![Value::Int(1), Value::Bool(true)]]
    );
}

#[test]
fn describes_range_defaults_without_folding_them() {
    let mut db = Session::default();
    db.execute_one("create table t(a bool default 2 between 1 and 3, b bool default 4 not between 1 and 2 + 1)").unwrap();
    let rows = db.execute_one("describe t").unwrap().rows;
    assert_eq!(rows[0][4], text("(2 BETWEEN 1 AND 3)"));
    assert_eq!(rows[1][4], text("(NOT (4 BETWEEN 1 AND (2 + 1)))"));
}

fn explain(db: &mut Session, query: &str) -> Vec<(String, String)> {
    let result = db.execute_one(&format!("explain {query}")).unwrap();
    assert_eq!(result.names, ["explain_key", "explain_value"]);
    result
        .rows
        .into_iter()
        .map(|row| {
            let [Value::Text(key), Value::Text(plan)] = row.as_slice() else {
                panic!("{row:?}")
            };
            (key.clone(), plan.clone())
        })
        .collect()
}

#[test]
fn explain_bound_empty_plans_preserve_logical_operators() {
    let mut db = Session::default();
    db.execute_one("set session explain_output='ALL'").unwrap();
    let base = "select * from (select sum(i) from range(100000000000) tbl(i))";
    let limit = explain(&mut db, &format!("{base} limit 0"));
    let filter = explain(&mut db, &format!("{base} where 1=0"));
    assert_eq!(
        limit
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>(),
        ["logical_plan", "logical_opt", "physical_plan"]
    );
    assert!(limit[0].1.starts_with("╭─ Limit "));
    assert!(filter[0].1.starts_with("╭─ Projection "));
    assert!(filter[0].1.contains("╭─ Filter "));
    assert!(
        filter[0]
            .1
            .contains("CAST(1 AS INTEGER) = CAST(0 AS INTEGER)")
    );
    for plan in [&limit, &filter] {
        assert_eq!(plan[0].1.matches("╭─ Projection ").count(), 2);
        assert!(plan[0].1.contains("╭─ Aggregate "));
        assert!(plan[0].1.contains("╭─ Range "));
        assert!(!plan[0].1.contains('~'));
    }
    assert_eq!(limit[1..], filter[1..]);
    assert_eq!(
        limit[1].1,
        "╭─ Empty Result ─╮\n│ ~0 rows        │\n╰────────────────╯\n"
    );
    assert_eq!(limit[2].1, "╭─ Empty Result ─╮\n╰────────────────╯\n");
    for sql in [
        "from range(7) where false",
        "from range(7) where 1=null",
        "from range(7) limit 1-1",
        "select sum(x) from generate_series(4) t(x) limit 0",
        "select cast('bad' as int) from range(2) limit 0",
    ] {
        assert_eq!(explain(&mut db, sql)[1..], limit[1..], "{sql}");
    }
    for sql in [
        "select missing from range(5) limit 0",
        "select sum(missing) from range(5) t(i) where false",
        "from range(5) where missing limit 0",
        "from (select missing from range(5)) where false",
    ] {
        assert!(
            db.execute_one(&format!("explain {sql}"))
                .unwrap_err()
                .contains("missing")
        );
    }
}

#[test]
fn explain_estimates_do_not_prove_emptiness() {
    let mut db = Session::default();
    db.execute_one("pragma explain_output='optimized_only'")
        .unwrap();
    for (sql, operator) in [
        ("from range(0)", "Range"),
        ("from range(5) limit 1", "Limit"),
        ("from range(5) where range<0", "Filter"),
    ] {
        let plans = explain(&mut db, sql);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].0, "logical_opt");
        assert!(plans[0].1.contains(operator));
        assert!(plans[0].1.contains("Range"));
        assert!(!plans[0].1.contains("Empty Result"));
    }
    let redundant = explain(&mut db, "from range(10) limit 20");
    assert!(redundant[0].1.contains("Range"));
    assert!(!redundant[0].1.contains("Limit"));
    let plans = explain(&mut db, "select sum(i) from range(5) t(i) where false");
    assert!(plans[0].1.contains("Aggregate"));
    assert!(plans[0].1.contains("~1 row "));
    assert!(plans[0].1.contains("Empty Result"));
    let plans = explain(
        &mut db,
        "from (select sum(x) as total from range(8) r(x)) where true",
    );
    assert!(plans[0].1.contains("Expressions: total"));
    assert!(plans[0].1.contains("~8 rows"));
    assert!(!plans[0].1.contains("Filter"));
}

#[test]
fn explain_output_is_connection_local_and_validated() {
    let mut db = Session::default();
    let query = "from range(3) limit 0";
    let default = explain(&mut db, query);
    db.execute_one("set explain_output='all'").unwrap();
    assert_eq!(explain(&mut db.connect(), query), default);
    for sql in ["set explain_output='bad'", "set session explain_output=ALL"] {
        assert!(db.execute_one(sql).is_err());
        assert_eq!(explain(&mut db, query).len(), 3);
    }
    for sql in [
        "reset explain_output",
        "set explain_output=default",
        "set explain_output='physical_only'",
    ] {
        db.execute_one("set explain_output='optimized_only'")
            .unwrap();
        db.execute_one(sql).unwrap();
        assert_eq!(explain(&mut db, query), default);
    }
}

#[test]
fn explain_preserves_grouping_with_bound_operands() {
    let mut db = Session::default();
    db.execute_one("set explain_output='all'").unwrap();
    let plans = explain(
        &mut db,
        "select (i+1)*2 from range(5) t(i) where i>0 and i<4",
    );
    for (_, plan) in plans {
        assert!(plan.contains("(i + 1) * 2"), "{plan}");
        assert!(plan.contains("(i > 0) AND (i < 4)"), "{plan}");
    }
}

#[test]
fn explain_uses_select_output_names_for_derived_bindings() {
    let mut db = Session::default();
    for query in [
        "select expr0 from (select sum(i) from range(3) t(i))",
        "select expr0 from (select range + 1 from range(3))",
        "select x from (select sum(i) as X from range(3) t(i))",
        "select x from (select range as X from range(3))",
    ] {
        db.execute_one(query).unwrap();
        explain(&mut db, query);
    }
}

#[test]
fn explain_does_not_initialize_random_streams() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.42)").unwrap();
    let expected = db.execute_one("select random()").unwrap().rows;
    for sql in [
        "select random() from range(1) limit 0",
        "from range(1) where random() > 0.5",
        "select sum(random()) from range(1)",
        "from range(case when true then 1 else random() end)",
        "from range(1) limit cast(random() as integer)",
    ] {
        db.execute_one("select setseed(0.42)").unwrap();
        assert!(db.execute_one(&format!("explain {sql}")).is_err(), "{sql}");
        assert_eq!(
            db.execute_one("select random()").unwrap().rows,
            expected,
            "{sql}"
        );
    }
}

use pointer::{Session, Value::*};

#[test]
fn spelling_follows_projection_slots_not_folded_aliases() {
    let mut s = Session::default();
    for sql in [
        "UNPIVOT (SELECT 1 a,2 A) ON COLUMNS(*)",
        "UNPIVOT (SELECT *,2 A FROM (SELECT 1 a)) ON COLUMNS(*)",
    ] {
        assert_eq!(
            s.execute_one(sql).unwrap().rows,
            [
                vec![Text("a".into()), Int(1)],
                vec![Text("A_1".into()), Int(2)]
            ]
        );
    }
    let sql = "UNPIVOT (SELECT 1 AS id,3 AS Ab) lhs CROSS JOIN (SELECT 2 AS id) rhs ON rhs.id";
    assert_eq!(
        s.execute_one(sql).unwrap().names,
        ["Ab", "id", "name", "value"]
    );
    let out = s
        .execute_one(&format!("SELECT * FROM ({sql}) WHERE ab = 3 ORDER BY AB"))
        .unwrap();
    assert_eq!(out.names, ["Ab", "id", "name", "value"]);
    assert_eq!(out.rows, [vec![Int(3), Int(2), Text("id".into()), Int(2)]]);
}

#[test]
fn duplicate_join_labels_depend_on_selector_form_not_value_slot() {
    let out = Session::default()
        .execute_one(
            r#"UNPIVOT (SELECT 1 AS id) lhs CROSS JOIN (SELECT 2 AS "ID") rhs
           ON rhs.id, COLUMNS('ID'), rhs.id AS other"#,
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(2), Text("id".into()), Int(2)],
            vec![Int(2), Text("ID".into()), Int(2)],
            vec![Int(2), Text("other".into()), Int(2)],
        ]
    );
}

#[test]
fn joined_selectors_bind_before_disambiguating_output_names() {
    let mut s = Session::default();
    let mut run = |selector: &str| {
        s.execute_one(&format!(
            "UNPIVOT (SELECT 1 AS id, 3 AS Ab) lhs CROSS JOIN (SELECT 2 AS id) rhs ON {selector}"
        ))
    };
    assert!(run("id").unwrap_err().to_string().contains("ambiguous"));
    assert_eq!(
        run("rhs.id").unwrap().rows,
        [vec![Int(3), Int(2), Text("id".into()), Int(2)]]
    );
    let out = run("COLUMNS('A')").unwrap();
    assert_eq!(out.names, ["id", "id_1", "name", "value"]);
    assert_eq!(out.rows, [vec![Int(1), Int(2), Text("Ab".into()), Int(3)]]);
}

#[test]
fn casts_can_be_grouped_in_both_forms() {
    for sql in [
        "UNPIVOT (SELECT 1 a, 'x' b) ON (a::VARCHAR), b",
        "FROM (SELECT 1 a, 'x' b) UNPIVOT (v FOR n IN ((a::VARCHAR), b))",
    ] {
        let out = Session::default().execute_one(sql).unwrap();
        assert_eq!(
            out.rows,
            [
                vec![Text("a".into()), Text("1".into())],
                vec![Text("b".into()), Text("x".into())]
            ]
        );
    }
}

#[test]
fn projected_source_aliases_preserve_spelling_for_regex_and_labels() {
    let out = Session::default()
        .execute_one(r#"UNPIVOT (SELECT * FROM (VALUES (1,2)) t("Ab",b)) ON COLUMNS('A')"#)
        .unwrap();
    assert_eq!(out.rows, [vec![Int(2), Text("Ab".into()), Int(1)]]);
}

#[test]
fn postfix_unpivot_uses_the_completed_join_or_prior_unpivot() {
    let mut s = Session::default();
    for join in ["cross join (select 2 b) u", "join (select 2 b) u on true"] {
        let out = s
            .execute_one(&format!(
                "from (select 1 a) t {join} unpivot (v for n in (*))"
            ))
            .unwrap();
        assert_eq!(
            out.rows,
            [
                vec![Text("a".into()), Int(1)],
                vec![Text("b".into()), Int(2)]
            ]
        );
    }
    for sql in [
        "from (select 1 a,2 b) t unpivot (v for n in (a)) unpivot (x for k in (b,v))",
        "unpivot (select 1 a,2 b) t unpivot (v for n in (a)) on b,v into name k value x",
    ] {
        let out = s.execute_one(sql).unwrap();
        assert_eq!(
            out.rows,
            [
                vec![Text("a".into()), Text("b".into()), Int(2)],
                vec![Text("a".into()), Text("v".into()), Int(1)]
            ]
        );
    }
}

#[test]
fn explicit_order_and_repeated_slots_are_per_input_row() {
    let out = Session::default()
        .execute_one(
            r#"UNPIVOT (VALUES (1,10,20),(2,30,40)) t(id,"Ab",b)
           ON b AS "First", ab, b AS 'again' INTO NAME k VALUE v"#,
        )
        .unwrap();
    assert_eq!(out.names, ["id", "k", "v"]);
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Text("First".into()), Int(20)],
            vec![Int(1), Text("Ab".into()), Int(10)],
            vec![Int(1), Text("again".into()), Int(20)],
            vec![Int(2), Text("First".into()), Int(40)],
            vec![Int(2), Text("Ab".into()), Int(30)],
            vec![Int(2), Text("again".into()), Int(40)],
        ]
    );
}

#[test]
fn selectors_search_declared_names_in_source_order() {
    let mut s = Session::default();
    s.execute(
        r#"CREATE TABLE t("xCol3" INT, id INT, "Co" INT);
                 INSERT INTO t VALUES (1,2,3);"#,
    )
    .unwrap();
    for selector in [
        "COLUMNS('Col*')",
        "* EXCLUDE (id)",
        "COLUMNS(* EXCLUDE id)",
        "COLUMNS(['co','xcol3'])",
    ] {
        let out = s.execute_one(&format!("UNPIVOT t ON {selector}")).unwrap();
        assert_eq!(out.names, ["id", "name", "value"]);
        assert_eq!(
            out.rows,
            [
                vec![Int(2), Text("xCol3".into()), Int(1)],
                vec![Int(2), Text("Co".into()), Int(3)],
            ]
        );
    }
}

#[test]
fn filter_generated_slot_not_the_same_named_residual() {
    let mut s = Session::default();
    s.execute(
        "CREATE TABLE w(id INT, a INT, b INT, g INT);
               INSERT INTO w VALUES (1,10,NULL,NULL),(2,NULL,5,7);",
    )
    .unwrap();
    let rows = [
        vec![Int(1), Null, Text("a".into()), Int(10)],
        vec![Int(2), Int(7), Text("b".into()), Int(5)],
    ];
    for query in [
        "SELECT id,g,n,g_1 FROM (UNPIVOT w ON a,b INTO NAME n VALUE g)",
        "SELECT * FROM w UNPIVOT EXCLUDE NULLS (g FOR n IN (a,b))",
        "SELECT id,g,n,n_1 FROM (UNPIVOT w ON a,b INTO NAME n VALUE n)",
    ] {
        assert_eq!(s.execute_one(query).unwrap().rows, rows);
    }
    let out = s
        .execute_one(
            "SELECT u.n,u.g_1 FROM w UNPIVOT INCLUDE NULLS (g FOR n IN (b AS B1,a)) u WHERE u.id=1",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Text("B1".into()), Null],
            vec![Text("a".into()), Int(10)]
        ]
    );
}

#[test]
fn bind_before_expansion_and_promote_values() {
    let mut s = Session::default();
    for query in [
        "UNPIVOT (SELECT 1 a, 'x' b WHERE false) ON *",
        "UNPIVOT (SELECT 1 a) ON missing",
        "UNPIVOT (SELECT 1 a) ON * EXCLUDE missing",
        "UNPIVOT (SELECT 1 a) ON COLUMNS(* EXCLUDE (a))",
        "UNPIVOT (SELECT 1 a) ON COLUMNS('z')",
        "UNPIVOT (SELECT 1 a) ON COLUMNS('[')",
    ] {
        assert!(s.execute_one(query).is_err(), "{query}");
    }
    let out = s
        .execute_one("UNPIVOT (SELECT 1 a, 'x' b) ON COLUMNS(*)::VARCHAR")
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Text("a".into()), Text("1".into())],
            vec![Text("b".into()), Text("x".into())]
        ]
    );
    let out = s
        .execute_one("UNPIVOT (SELECT 1 a, 2::BIGINT b) ON *")
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Text("a".into()), BigInt(1)],
            vec![Text("b".into()), BigInt(2)]
        ]
    );
}

#[test]
fn expansion_is_bounded_before_materializing() {
    let selectors = vec!["i"; 1001].join(",");
    let err = Session::default()
        .execute_one(&format!("UNPIVOT range(1000) t(i) ON {selectors}"))
        .unwrap_err();
    assert!(err.to_string().contains("UNPIVOT row limit"));
}

#[test]
fn created_star_disambiguates_retained_names() {
    let mut s = Session::default();
    s.execute_one("CREATE TABLE t AS SELECT *, 3 AS id FROM (UNPIVOT (SELECT 1 AS ID,2 a) ON a)")
        .unwrap();
    assert_eq!(
        s.execute_one("SELECT id,id_1 FROM t").unwrap().rows,
        [vec![Int(1), Int(3)]]
    );
}

#[test]
fn created_source_aliases_retain_spelling_for_regex() {
    for projection in ["*", "jan"] {
        let mut s = Session::default();
        s.execute_one(&format!(
            "CREATE TABLE t AS SELECT {projection} FROM (VALUES(1)) s(Jan)"
        ))
        .unwrap();
        assert_eq!(
            s.execute_one("UNPIVOT t ON COLUMNS('^Jan$')").unwrap().rows,
            [vec![Text("Jan".into()), Int(1)]]
        );
    }
}

#[test]
fn ordered_pages_preserve_declared_names() {
    let mut s = Session::default();
    s.execute_one("CREATE TABLE t AS SELECT * FROM (VALUES(2),(1)) s(Jan)")
        .unwrap();
    s.execute_one("CREATE TABLE page AS SELECT * FROM t ORDER BY jan LIMIT 1")
        .unwrap();
    for source in ["page", "(SELECT jan FROM t ORDER BY jan LIMIT 1)"] {
        assert_eq!(
            s.execute_one(&format!("UNPIVOT {source} ON COLUMNS('^Jan$')"))
                .unwrap()
                .rows,
            [vec![Text("Jan".into()), Int(1)]]
        );
    }
}

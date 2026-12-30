use Value::{BigInt, Int, Null};
use pointer::{Session, Value};

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn ordered_matches_include_fuzzy_scores_and_suffixes() {
    let mut db = Session::default();
    let result = db
        .execute_one("from sql_auto_complete('select strp') limit 3")
        .unwrap();
    assert_eq!(
        result.names,
        [
            "suggestion",
            "suggestion_start",
            "suggestion_type",
            "suggestion_score",
            "extra_char"
        ]
    );
    assert_eq!(
        result.rows,
        [
            vec![
                text("strpos"),
                Int(7),
                text("scalar_function"),
                BigInt(0),
                Null
            ],
            vec![
                text("strptime"),
                Int(7),
                text("scalar_function"),
                BigInt(0),
                Null
            ],
            vec![
                text("try_strptime"),
                Int(7),
                text("scalar_function"),
                BigInt(4),
                Null
            ],
        ]
    );
    let result = db
        .execute_one(
            "from sql_auto_complete('select sum(x) over (pa',
                                max_suggestion_count=2, max_exact_suggestion_count:=1)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![
                text("partition "),
                Int(20),
                text("keyword"),
                BigInt(0),
                text(" ")
            ],
            vec![
                text("range "),
                Int(20),
                text("keyword"),
                BigInt(2),
                text(" ")
            ],
        ]
    );
}

#[test]
fn quoted_catalog_entries_follow_transaction_visibility() {
    let mut db = Session::default();
    db.execute(
        r#"begin; create table "Blue Birds"("Wing Size" int, "Wing""Span" int, "WingTag" int)"#,
    )
    .unwrap();
    let tables = "select a.suggestion from sql_auto_complete('from Blu') a where suggestion_type='table' and suggestion_score=0";
    assert_eq!(
        db.execute_one(tables).unwrap().rows,
        [vec![text("\"Blue Birds\"")]]
    );
    assert_eq!(
        db.execute_one("select suggestion from sql_auto_complete('select win') limit 3")
            .unwrap()
            .rows,
        [
            vec![text("\"Wing Size\"")],
            vec![text("\"Wing\"\"Span\"")],
            vec![text("WingTag")]
        ]
    );
    db.execute_one("rollback").unwrap();
    assert!(db.execute_one(tables).unwrap().rows.is_empty());
}

#[test]
fn partial_tokens_use_byte_offsets_and_only_the_last_statement() {
    let mut db = Session::default();
    for (sql, word, offset) in [
        ("select café; -- later\n  crEa", "CREATE ", 25),
        ("select $$a; b$$ fr", "from ", 16),
        ("select x from o order by x nulls l", "last ", 33),
        ("select x::uinte", "uinteger", 10),
        ("FROM read_par", "read_parquet", 5),
    ] {
        let q =
            format!("select suggestion, suggestion_start from sql_auto_complete('{sql}') limit 1");
        assert_eq!(
            db.execute_one(&q).unwrap().rows,
            [vec![text(word), Int(offset)]],
            "{sql}"
        );
    }
    for input in [
        "select /* unfinished",
        "select -- comment",
        "select ''unfinished",
    ] {
        let q = format!("from sql_auto_complete('{input}')");
        assert!(db.execute_one(&q).unwrap().rows.is_empty());
    }
    let deep = format!("from sql_auto_complete('select {}')", "(".repeat(500));
    db.execute_one(&deep).unwrap();
}

#[test]
fn validates_arguments_and_accepts_constant_expressions() {
    let mut db = Session::default();
    for args in [
        "",
        "null",
        "42",
        "'x', bogus=2",
        "'x',max_suggestion_count=-1",
        "'x','y'",
    ] {
        assert!(
            db.execute_one(&format!("from sql_auto_complete({args})"))
                .is_err()
        );
    }
    let out = db
        .execute_one("select suggestion from sql_auto_complete(concat('from ', 'mai')) limit 1")
        .unwrap();
    assert_eq!(out.rows, [vec![text("main.")]]);
}

use pointer::{
    Session,
    Value::{self, *},
};

fn row(sql: &str) -> Vec<Value> {
    Session::default().execute_one(sql).unwrap().rows.remove(0)
}

#[test]
fn json_boolean_settings() {
    let mut db = Session::default();
    for (json, expected) in [(r#""false""#, false), ("2", true)] {
        db.execute_one(&format!("set preserve_insertion_order='{json}'::json"))
            .unwrap();
        assert_eq!(
            db.execute_one("select current_setting('preserve_insertion_order')")
                .unwrap()
                .rows,
            [[Bool(expected)]]
        );
    }
}

#[test]
fn json_numeric_strings_reject_decimal_separators() {
    for ty in ["int", "float", "double"] {
        assert!(
            Session::default()
                .execute_one(&format!(r#"select '"1_000"'::json::{ty}"#))
                .is_err()
        );
    }
    assert_eq!(
        row(r#"select '"0x1_0"'::json::int, '"0b1_0"'::json::int, '1_000'::int"#),
        [Int(16), Int(2), Int(1000)]
    );
}

#[test]
fn json_columns_validate_before_appending_and_preserve_input() {
    let mut db = Session::default();
    db.execute("create table t(j json); insert into t values ('[ 1, 2 ]'),(NULL)")
        .unwrap();
    assert!(
        db.execute_one("insert into t values ('true'), ('[1,,]')")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select j,j::varchar,json(j) from t")
            .unwrap()
            .rows,
        [
            vec![
                Json("[ 1, 2 ]".into()),
                Text("[ 1, 2 ]".into()),
                Json("[1,2]".into())
            ],
            vec![Null, Null, Null]
        ]
    );
    assert!(db.execute_one("select 'false true'::json").is_err());
    assert!(db.execute_one("select json_extract('bad', '$')").is_err());
}

#[test]
fn valid_checks_whole_documents_and_unicode() {
    assert_eq!(
        row(
            r#"select json_valid('{"a":[inf,NaN,-Infinity,],}'), json_valid('01'), json_valid('"\ud800"'), json_valid('1x'), json_valid(NULL), not json_valid(''),not null"#
        ),
        [
            Bool(true),
            Bool(false),
            Bool(false),
            Bool(false),
            Null,
            Bool(true),
            Null
        ]
    );
    let nested = format!("{}0{}", "[".repeat(150), "]".repeat(150));
    assert!(
        Session::default()
            .execute_one(&format!("select json_valid('{nested}')"))
            .is_err()
    );
}

#[test]
fn distinguish_missing_json_null_and_sql_null() {
    assert_eq!(
        row(
            "select j->0, j->>0, j->1, json_exists(j,'$[0]'), json_exists(j,'$[1]'), json_type(j,'$[0]'),json_type(j,'$[1]'),json_value(j,0),json_extract(j,NULL) from (select json '[null]' as j) t"
        ),
        [
            Json("null".into()),
            Null,
            Null,
            Bool(true),
            Bool(false),
            Text("NULL".into()),
            Null,
            Null,
            Null
        ]
    );
}

#[test]
fn integer_paths_are_for_extraction_only() {
    assert_eq!(
        row("select json_extract('[1,2]',0::tinyint),json_extract_string('[1,2]',(-1)::smallint)"),
        [Json("1".into()), Text("2".into())]
    );
    assert_eq!(
        row("select json_extract('[1]',(-1)::bigint)"),
        [Json("1".into())]
    );
    for fun in ["json_exists", "json_type", "json_array_length"] {
        let sql = format!("select {fun}('[1]',0)");
        assert!(Session::default().execute_one(&sql).is_err());
    }
}

#[test]
fn list_cast_preserves_json_strings() {
    assert_eq!(
        row("select regexp_extract_all('12','[0-9]')::json"),
        [Json(r#"["1","2"]"#.into())]
    );
}

#[test]
fn json_defaults_survive_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(i int,j json default json_extract('[2]',0)); insert into t(i) values (1)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    let info = db.execute_one("describe t").unwrap();
    assert_eq!(info.rows[1][1], Text("JSON".into()));
    assert_eq!(info.rows[1][4], Text("json_extract('[2]', 0)".into()));
    db.execute_one("insert into t(i) values (2)").unwrap();
    assert_eq!(
        db.execute_one("select j from t").unwrap().rows,
        vec![vec![Json("2".into())]; 2]
    );
}

#[test]
fn paths_arrows_aliases_and_dynamic_keys() {
    assert_eq!(
        row(
            r#"select j->k->-1->>'a/b~' = '🦆', json_extract_path_text(j,'/x.y/0/a~1b~0'), json_extract_path(j,'$."x.y"[#-1]'), json_array_length(j,k),json_value(j,'/x.y/0/a~1b~0'),json_value(j,k)
    from (select '{"x.y":[{"a/b~":"\ud83e\udd86"}]}'::json as j,'x.y' as k) t"#
        ),
        [
            Bool(true),
            Text("🦆".into()),
            Json(r#"{"a/b~":"🦆"}"#.into()),
            Int(1),
            Text("\"🦆\"".into()),
            Null
        ]
    );
    for path in [
        "$.missing[",
        "$[]",
        "$[*]",
        "$..key",
        "$[12345678901234567890]",
    ] {
        assert!(
            Session::default()
                .execute_one(&format!("select '{{}}' -> '{path}'"))
                .is_err()
        );
    }
}

#[test]
fn order_duplicates_large_numbers_and_scalar_casts() {
    assert_eq!(
        row(
            r#"select json('{ "b": 1, "a": 2, "b": 3 }'), '{"b":1,"b":3}'->'b', json_type('18446744073709551615'), '18446744073709551616'->'$', ('[true]'->0)::boolean, ('[-42]'->0)::int"#
        ),
        [
            Json(r#"{"b":1,"a":2,"b":3}"#.into()),
            Json("1".into()),
            Text("UBIGINT".into()),
            Json("18446744073709551616".into()),
            Bool(true),
            Int(-42)
        ]
    );
}

#[test]
fn mixed_sort_checks_every_string_against_json() {
    let window = "select rank() over (order by j) from (values ('1'),(json '2'),('bad')) t(j)";
    assert_eq!(
        Session::default().execute_one(window).unwrap_err(),
        "Malformed JSON"
    );
    for suffix in ["", " limit 1"] {
        let sql = format!("values ('1'),(json '2'),('not-json') order by 1{suffix}");
        assert!(Session::default().execute_one(&sql).is_err());
    }
}

#[test]
fn json_fractional_numbers_use_numeric_rounding() {
    assert_eq!(
        row("select '2.5'::json::int, '-2.5'::json::int, '3.5'::json::int"),
        [Int(2), Int(-2), Int(4)]
    );
}

#[test]
fn json_string_boolean_cast() {
    assert_eq!(
        row(r#"select '"true"'::json::boolean, '"False"'::json::boolean"#),
        [Bool(true), Bool(false)]
    );
    assert!(
        Session::default()
            .execute_one(r#"select '"other"'::json::boolean"#)
            .is_err()
    );
}

#[test]
fn path_keys_keep_non_quote_escapes_literal() {
    assert_eq!(
        row(r#"select '{"a\\n":1,"a\n":2}' -> '$."a\n"', '{"a\"b":3}' -> '$."a\"b"'"#),
        [Json("1".into()), Json("3".into())]
    );
}

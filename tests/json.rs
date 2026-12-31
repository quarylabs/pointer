use pointer::{
    Session,
    Value::{self, *},
};

fn row(sql: &str) -> Vec<Value> {
    Session::default().execute_one(sql).unwrap().rows.remove(0)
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

#[test]
fn path_lists_retain_types_across_scalar_subqueries() {
    assert_eq!(
        row(
            "select (select json_exists('{}',['a'])) = json_exists('{}',['x']),
            json_array_length((select '[1,2]'),['$','missing']),
            (select json_extract('{}',['a'])) is null"
        ),
        [Bool(true), IntList(vec![Some(2), None].into()), Bool(false)]
    );
}

#[test]
fn path_lists_bind_as_typed_membership_operands() {
    assert_eq!(
        row(
            "select json_exists('{}',['a']) in (json_exists('{}',['x'])),
             json_type('{}',['a']) not in (json_type('{}',['$'])),
             json_array_length('[]',['$']) in (select json_array_length('[]',['$'])),
             json_extract('{}',['a']) in (select json_extract('{}',['b']))"
        ),
        vec![Bool(true); 4]
    );
}

#[test]
fn text_list_equality_compares_missing_elements_in_place() {
    assert_eq!(
        row("select nullif(json_type('{}',['a']),json_type('{}',['a']))"),
        [Null]
    );
    assert_eq!(
        row(r#"select json_type('{}',['a'])=json_type('{}',['a']),
        json_extract_string('{"a":"1"}',['a','b']) <> json_extract_string('{"a":"1"}',['b','a']),
        json_type(NULL,['a'])=json_type('{}',['a'])"#),
        [Bool(true), Bool(true), Null]
    );
    assert_eq!(
        row(
            "select a from (values ('[1]'),('[]')) t(a) join (values ('[1]')) u(b) on json_type(a,['$[0]'])=json_type(b,['$[0]'])"
        ),
        [Text("[1]".into())]
    );
}

#[test]
fn cross_join_shares_projected_json_payloads() {
    let sql = format!(
        "select x from (select json_extract('[{}]', ['$']) as x) t cross join range(2)",
        "1,".repeat(32768)
    );
    let result = Session::default().execute_one(&sql).unwrap();
    let (JsonList(a), JsonList(b)) = (&result.rows[0][0], &result.rows[1][0]) else {
        panic!("expected JSON lists")
    };
    assert!(std::sync::Arc::ptr_eq(a, b));
}

#[test]
fn list_paths_survive_storage_and_preserve_order() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        r#"create table t as select json_array_length(j,['a']) as sizes,
                json_exists(j,['a']) as present, json_extract(j,['a']) as items
                from (values ('{}'),('{"a":[1]}'),('{"a":[]}'),('{}')) v(j);
                create table d(i int, j json default json_exists('{}',['a''b'])::json)"#,
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    let info = db.execute_one("describe t").unwrap();
    for (col, ty) in info.rows.iter().zip(["INTEGER[]", "BOOLEAN[]", "JSON[]"]) {
        assert_eq!(col[1], Text(ty.into()));
    }
    assert_eq!(
        db.execute_one("select distinct sizes from t order by sizes")
            .unwrap()
            .rows,
        [
            vec![IntList(vec![Some(0)].into())],
            vec![IntList(vec![Some(1)].into())],
            vec![IntList(vec![None].into())]
        ]
    );
    db.execute_one("insert into d(i) values (1)").unwrap();
    assert_eq!(
        db.execute_one("select j from d").unwrap().rows,
        [vec![Json("[false]".into())]]
    );
}

#[test]
fn ordered_path_lists_preserve_missing_and_null_values() {
    let result = row(r#"select
        json_array_length(j, ['$.a', 'b', '/c', 'missing', 'n', 'a']),
        json_exists(j, ['$.n', '$.missing', 'n']),
        json_type(j, ['n', 'missing']),
        j -> ['n','missing','a'],
        j ->> ['n','missing','s'],
        json_value(j, ['a','c','n','missing'])
        from (select json '{"a":[1,2],"b":[],"c":42,"n":null,"s":"NULL"}' as j) t"#);
    assert_eq!(
        result,
        [
            IntList(vec![Some(2), Some(0), Some(0), None, Some(0), Some(2)].into()),
            BoolList(vec![Some(true), Some(false), Some(true)].into()),
            TextList(vec![Some("NULL".into()), None].into()),
            JsonList(vec![Some("null".into()), None, Some("[1,2]".into())].into()),
            TextList(vec![None, None, Some("NULL".into())].into()),
            TextList(vec![None, Some("42".into()), None, None].into()),
        ]
    );
    assert_eq!(result[2].to_string(), "['NULL', NULL]");
    assert_eq!(result[3].to_string(), "[null, NULL, [1,2]]");
}

#[test]
fn path_lists_propagate_sql_null_and_validate_all_paths() {
    assert_eq!(
        row("select json_exists(NULL,['a']), json_array_length(NULL,[]), json_extract('[]', NULL)"),
        [Null, Null, Null]
    );
    assert_eq!(row("select json_exists('null',[])")[0].to_string(), "[]");
    for sql in [
        "select json_exists('bad',[])",
        "select json_type(NULL,['a', '$.bad['])",
        "select json_array_length('{}',['a',NULL])",
        "select json_extract('[]',['$[*]'])",
        "select json_exists('{}',[p]) from (select 'a' as p) t",
        "select json_exists('{}',p) from (select json_extract_string('[]',['a']) as p) t",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn json_cast_uses_typed_list_items_not_sql_display() {
    assert_eq!(
        row(r#"select
        json_extract_string('["true","a,b"]', ['$[0]','$[1]','missing'])::json,
        json_extract('["true",null]', ['$[0]','$[1]','missing'])::json,
        json_exists('null',['$','missing'])::json,
        json_array_length('[]',['$','missing'])::json"#),
        [
            Json(r#"["true","a,b",null]"#.into()),
            Json(r#"["true",null,null]"#.into()),
            Json("[true,false]".into()),
            Json("[0,null]".into())
        ]
    );
}

#[test]
fn parentheses_preserve_constant_path_lists() {
    assert_eq!(
        row("select json_exists('{}', ((['a']))), '[]' -> (['$'])")
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["[false]", "[[]]"]
    );
    assert!(
        Session::default()
            .execute_one("select json_exists('{}', (['a'])")
            .is_err()
    );
}

#[test]
fn arrow_cast_requires_parenthesizing_the_result() {
    for sql in [
        "select '{}' -> (['a'])::json",
        "select '{}' ->> ['a']::varchar",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(row("select ('{}' -> ['a'])::json"), [Json("[null]".into())]);
}

use pointer::{Session, Value};

fn fixture(text: &str) -> Session {
    Session::with_json_fixtures([("data/json/input.json".into(), text.into())]).unwrap()
}

#[test]
fn only_registered_bytes_are_visible() {
    let mut session = fixture("[1]");
    let sql = "from read_json('{DATA_DIR}/json/input.json')";
    assert!(Session::default().execute_one(sql).is_err());
    assert_eq!(
        session.execute_one(sql).unwrap().rows,
        [vec![Value::BigInt(1)]]
    );
    assert!(
        session
            .execute_one("from read_json('data/json/other.json')")
            .is_err()
    );
    for path in [
        "/data/json/input.json",
        "data/json/../input.json",
        "data/json//input.json",
        "data/json/.hidden.json",
        "data/json/*.json",
        "data/json/input.csv",
        "https://host/data/json/input.json",
        "data/json/a\\b.json",
    ] {
        assert!(Session::with_json_fixtures([(path.into(), "[]".into())]).is_err());
        assert!(
            session
                .execute_one(&format!("from read_json('{path}')"))
                .is_err()
        );
    }
    assert!(
        Session::with_json_fixtures([("data/json/x.json".into(), " ".repeat(262145))]).is_err()
    );
}

#[test]
fn records_merge_across_lines_and_lists() {
    let mut session = fixture(
        r#"{"id":1,"obj":{"x":1},"a":[1,null]}
{"id":2,"obj":{"y":true},"a":[2.5]}"#,
    );
    let out = session
        .execute_one("select id, obj, a from read_ndjson_auto('data/json/input.json') order by id")
        .unwrap();
    assert_eq!(
        out.rows[0][1],
        Value::Struct(vec![
            ("x".into(), Value::BigInt(1)),
            ("y".into(), Value::Null)
        ])
    );
    assert_eq!(
        out.rows[0][2],
        Value::List(vec![Value::Real(1.0), Value::Null])
    );
    let out = session
        .execute_one("select obj.y from read_json_auto('data/json/input.json') where id=2")
        .unwrap();
    assert_eq!(out.rows, [vec![Value::Bool(true)]]);
}

#[test]
fn threshold_merges_similar_children_but_not_incompatible_records() {
    let mut session = fixture(r#"{"a":{"k":[1]},"b":{"u":1}}"#);
    let out = session
        .execute_one("from read_json('data/json/input.json',map_inference_threshold=1)")
        .unwrap();
    assert_eq!(out.names, ["a", "b"]);
    assert_eq!(
        out.rows[0][0],
        Value::Map(vec![("k".into(), Value::List(vec![Value::BigInt(1)]))])
    );
    assert_eq!(
        out.rows[0][1],
        Value::Map(vec![("u".into(), Value::BigInt(1))])
    );
    let mut session = fixture(r#"{"id":1,"attrs":{"a":{"n":"0"},"b":{"n":"1"}}}"#);
    let out = session
        .execute_one(
            "select attrs.a from read_json('data/json/input.json',map_inference_threshold=2)",
        )
        .unwrap();
    assert_eq!(out.rows[0][0].to_string(), "{'n': 0}");
    let out = session
        .execute_one("from read_json('data/json/input.json',map_inference_threshold=0)")
        .unwrap();
    assert!(matches!(out.rows[0][1], Value::Map(_)));
}

#[test]
fn explicit_columns_and_errors() {
    let mut session = fixture(r#"[4, "hello"]"#);
    let sql = "from read_json_auto('data/json/input.json',columns={'v':'VARCHAR','k':'VARCHAR'}";
    assert!(
        session
            .execute_one(&format!("{sql})"))
            .unwrap_err()
            .contains("Invalid Input Error")
    );
    assert_eq!(
        session
            .execute_one(&format!("{sql},ignore_errors=true)"))
            .unwrap()
            .rows,
        vec![vec![Value::Null; 2]; 2]
    );
    assert_eq!(
        session
            .execute_one("from read_json_auto('data/json/input.json',columns={'v':'VARCHAR'})")
            .unwrap()
            .rows,
        [
            vec![Value::Text("4".into())],
            vec![Value::Text("hello".into())]
        ]
    );
    assert!(
        session
            .execute_one("from read_json('data/json/input.json',columns={id:NULL::VARCHAR})")
            .unwrap_err()
            .contains("Binder Error")
    );
    for option in [
        "unknown=true",
        "map_inference_threshold=-2",
        "ignore_errors=true,ignore_errors=false",
    ] {
        assert!(
            session
                .execute_one(&format!("from read_json('data/json/input.json',{option})"))
                .is_err()
        );
    }
}

#[test]
fn malformed_duplicate_and_excessive_inputs_fail_closed() {
    let sql = "from read_json('data/json/input.json')";
    for text in [r#"{"x":1,"x":2}"#, r#"{"x": "#, "1\ninvalid"] {
        assert!(
            fixture(text)
                .execute_one(sql)
                .unwrap_err()
                .contains("Invalid Input Error")
        );
    }
    let deep = format!("{}1{}", "[".repeat(50), "]".repeat(50));
    assert!(
        fixture(&deep)
            .execute_one(sql)
            .unwrap_err()
            .contains("depth limit")
    );
    let sparse = (0..510)
        .map(|i| format!(r#"{{"c{i}":1}}"#))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        fixture(&sparse)
            .execute_one("from read_json('data/json/input.json',map_inference_threshold=-1)")
            .unwrap_err()
            .contains("expansion limit")
    );
}

#[test]
fn qualify_alias_precedes_nested_fields() {
    let mut session = fixture(r#"{"alias":{"keep":false}}"#);
    let result=session.execute_one("select true as keep, row_number() over () as r from read_json('data/json/input.json') qualify alias.keep").unwrap();
    assert_eq!(result.rows.len(), 1);
}

#[test]
fn map_keys_retain_spelling_while_table_columns_fold_case() {
    let mut session = fixture(r#"{"id":1,"attrs":{"SomeKey":4}}"#);
    let result=session.execute_one("select t.ID, attrs.SomeKey, attrs.\"SomeKey\", attrs.somekey from read_json('data/json/input.json',map_inference_threshold=1) t").unwrap();
    assert_eq!(
        result.rows[0],
        [
            Value::BigInt(1),
            Value::BigInt(4),
            Value::BigInt(4),
            Value::Null
        ]
    );
}

#[test]
fn nonfinite_values_in_inferred_and_declared_columns() {
    for option in ["", ",columns={n:'DOUBLE'}"] {
        let mut session = fixture("[NaN,Infinity,-Infinity]");
        let out = session
            .execute_one(&format!("from read_json('data/json/input.json'{option})"))
            .unwrap();
        assert!(matches!(out.rows[0][0],Value::Real(n) if n.is_nan()));
        assert_eq!(out.rows[1][0], Value::Real(f64::INFINITY));
        assert_eq!(out.rows[2][0], Value::Real(f64::NEG_INFINITY));
    }
}

#[test]
fn scalar_projections_retain_inferred_types() {
    let mut session = fixture(r#"[{"id":1,"obj":{"n":3}},{"id":2,"obj":{"n":null}}]"#);
    session
        .execute_one(
            "create table result as select obj.n as n from read_json('data/json/input.json')",
        )
        .unwrap();
    assert_eq!(
        session
            .execute_one("select coalesce(n,0) from result")
            .unwrap()
            .rows,
        [vec![Value::BigInt(3)], vec![Value::BigInt(0)]]
    );
    let out=session.execute_one("select coalesce(obj.n,0) from read_json('data/json/input.json',map_inference_threshold=1)").unwrap();
    assert_eq!(out.rows, [vec![Value::BigInt(3)], vec![Value::BigInt(0)]]);
}

#[test]
fn using_joins_bind_the_visible_nested_key() {
    let mut session = Session::with_json_fixtures([
        ("data/json/a.json".into(), r#"{"k":null}"#.into()),
        ("data/json/b.json".into(), r#"{"k":{"v":42}}"#.into()),
    ])
    .unwrap();
    for join in ["right", "full"] {
        let result=session.execute_one(&format!("select k.v from read_json('data/json/a.json') a {join} join read_json('data/json/b.json') b using (k) where k.v is not null")).unwrap();
        assert_eq!(result.rows, [vec![Value::BigInt(42)]]);
    }
}

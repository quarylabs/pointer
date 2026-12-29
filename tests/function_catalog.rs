use pointer::{Session, Value};

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn list(items: &[&str]) -> Value {
    Value::TextList(items.iter().map(|s| Some((*s).into())).collect())
}

#[test]
fn builtins_expose_typed_metadata_not_executable_functions() {
    let mut db = Session::default();
    let result = db.execute_one("FROM DuckDB_Functions()").unwrap();
    assert_eq!(result.names.len(), 21);
    assert_eq!(result.rows.len(), 3435);
    let window: Vec<_> = result
        .rows
        .iter()
        .filter(|r| r[5] == text("window"))
        .collect();
    assert_eq!(window.len(), 14);
    let lag = window.iter().find(|r| r[3] == text("lag")).unwrap();
    assert_eq!(lag[8], Value::TextMap(vec![]));
    assert_eq!(lag[10], list(&["col", "offset", "default"]));
    assert_eq!(lag[11], list(&["T", "BIGINT", "ANY"]));
    assert_eq!(lag[14], Value::Bool(false));
    assert!(matches!(lag[17], Value::BigInt(_)));
    assert!(
        window
            .iter()
            .any(|r| r[3] == text("rank_dense") && r[4] == text("dense_rank"))
    );
    assert!(
        result
            .rows
            .iter()
            .any(|r| r[3] == text("ago") && r[11] == Value::TextList(vec![None]))
    );
    assert!(db.execute_one("FROM duckdb_functions(1)").is_err());
    assert!(db.execute_one("SELECT variant_contains(1, 2)").is_err());

    db.execute_one("CREATE TABLE defs AS FROM duckdb_functions() LIMIT 0")
        .unwrap();
    let schema = db.execute_one("DESCRIBE defs").unwrap();
    assert_eq!(schema.rows[8][1], text("MAP(VARCHAR, VARCHAR)"));
    assert_eq!(schema.rows[18][1], text("VARCHAR[]"));
}

#[test]
fn overloads_keep_their_own_documentation() {
    let mut db = Session::default();
    let result = db.execute_one("SELECT parameter_types, parameters[-1], description, categories, examples[1], function_oid
        FROM duckdb_functions() WHERE function_name = 'variant_extract' ORDER BY ALL").unwrap();
    let [index, field] = result.rows.as_slice() else {
        panic!("expected two overloads")
    };
    assert_eq!(index[0], list(&["VARIANT", "UINTEGER"]));
    assert_eq!(field[0], list(&["VARIANT", "VARCHAR"]));
    assert_eq!(index[1], text("index"));
    assert_eq!(field[1], text("field"));
    for row in [index, field] {
        assert!(row[2].to_string().contains(&row[1].to_string()));
        assert_eq!(row[3], list(&["variant"]));
        assert!(matches!(&row[4], Value::Text(s) if s.starts_with("variant_extract(")));
    }
    assert_ne!(index[4], field[4]);
    assert_eq!(index[5], field[5]);
}

#[test]
fn list_indexes_are_one_based_and_nullable() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "SELECT xs[1], xs[-1], xs[0], xs[3], xs[-3], xs[NULL]
        FROM (SELECT regexp_extract_all('a b', '[a-z]') AS xs) t",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            text("a"),
            text("b"),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        ]]
    );
    assert!(db.execute_one("SELECT 1[1]").is_err());
}

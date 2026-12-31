use pointer::{Session, Value};
use std::collections::BTreeMap;

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn keyword_categories_preserve_overlapping_entries() {
    let mut db = Session::default();
    let result = db
        .execute_one("SELECT duckdb_keywords.* FROM DuckDB_Keywords()")
        .unwrap();
    assert_eq!(result.names, ["keyword_name", "keyword_category"]);
    assert_eq!(result.rows.len(), 512);
    let mut counts = BTreeMap::new();
    for row in &result.rows {
        let [Value::Text(_), Value::Text(category)] = row.as_slice() else {
            panic!("unexpected keyword row: {row:?}");
        };
        *counts.entry(category.as_str()).or_insert(0) += 1;
    }
    assert_eq!(
        counts,
        BTreeMap::from([
            ("column_name", 55),
            ("reserved", 76),
            ("type_function", 36),
            ("unreserved", 345),
        ])
    );
    let categories = db
        .execute_one(
            r#"SELECT k.category FROM "duckdb_keywords"() AS k(word, category)
           WHERE k.word = 'map' ORDER BY category"#,
        )
        .unwrap();
    assert_eq!(
        categories.rows,
        [vec![text("column_name")], vec![text("type_function")]]
    );
}

#[test]
fn metadata_schemas_survive_empty_scans_and_limit_zero() {
    let mut db = Session::default();
    for (function, columns) in [
        (
            "duckdb_grammar_extensions",
            &[
                ("name", "VARCHAR"),
                ("description", "VARCHAR"),
                ("active", "BOOLEAN"),
            ][..],
        ),
        (
            "duckdb_coordinate_systems",
            &[
                ("database_name", "VARCHAR"),
                ("database_oid", "BIGINT"),
                ("schema_name", "VARCHAR"),
                ("schema_oid", "BIGINT"),
                ("crs_oid", "BIGINT"),
                ("crs_name", "VARCHAR"),
                ("auth_name", "VARCHAR"),
                ("auth_code", "VARCHAR"),
                ("projjson", "VARCHAR"),
                ("wkt2_2019", "VARCHAR"),
            ][..],
        ),
    ] {
        let sql = format!("FROM {function}() LIMIT 0");
        let empty = db.execute_one(&sql).unwrap();
        assert!(empty.rows.is_empty());
        assert_eq!(empty.names, columns.iter().map(|c| c.0).collect::<Vec<_>>());
        db.execute_one(&format!("CREATE TABLE {function} AS {sql}"))
            .unwrap();
        let schema = db.execute_one(&format!("DESCRIBE {function}")).unwrap();
        assert_eq!(schema.rows.len(), columns.len());
        for (column, &(name, ty)) in schema.rows.iter().zip(columns) {
            assert_eq!(column[..2], [text(name), text(ty)]);
        }
        assert!(db.execute_one(&format!("FROM {function}(1)")).is_err());
    }
    assert!(
        db.execute_one("FROM duckdb_grammar_extensions()")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn embedded_coordinate_definitions() {
    let rows = Session::default()
        .execute_one("FROM duckdb_coordinate_systems() ORDER BY crs_oid")
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 2);
    for (row, (oid, code, name, json_len, wkt_len)) in rows.iter().zip([
        (22396, "CRS84", "WGS 84 (CRS84)", 1402, 852),
        (22397, "CRS83", "NAD83 (CRS83)", 1511, 1292),
    ]) {
        assert_eq!(
            row[..8],
            [
                text("system"),
                Value::BigInt(0),
                text("main"),
                Value::BigInt(20000),
                Value::BigInt(oid),
                text(&format!("OGC:{code}")),
                text("OGC"),
                text(code)
            ]
        );
        let [Value::Text(json), Value::Text(wkt)] = &row[8..] else {
            panic!("missing definitions")
        };
        assert_eq!((json.len(), wkt.len()), (json_len, wkt_len));
        assert!(json.contains(&format!(r#""type":"GeographicCRS","name":"{name}""#)));
        assert!(json.ends_with(&format!(r#""authority":"OGC","code":"{code}"}}}}"#)));
        assert!(wkt.starts_with(&format!(r#"GEOGCRS["{name}","#)));
        assert!(wkt.ends_with(&format!(r#"ID["OGC","{code}"]]"#)));
    }
}

#[test]
fn binding_distinguishes_zero_arguments_from_a_bare_table() {
    let mut db = Session::default();
    assert!(db.execute_one("FROM duckdb_keywords(1)").is_err());
    assert!(db.execute_one("FROM duckdb_keywords").is_err());
    db.execute("CREATE TABLE duckdb_keywords AS FROM duckdb_keywords() LIMIT 0")
        .unwrap();
    let columns = db.execute_one("DESCRIBE duckdb_keywords").unwrap();
    assert_eq!(columns.rows.len(), 2);
    for column in columns.rows {
        assert_eq!(column[1], text("VARCHAR"));
    }
    assert!(
        db.execute_one("FROM duckdb_keywords")
            .unwrap()
            .rows
            .is_empty()
    );
    assert_eq!(
        db.execute_one("FROM duckdb_keywords()").unwrap().rows.len(),
        512
    );
    assert!(
        db.execute_one(
            "CREATE TABLE IF NOT EXISTS duckdb_keywords AS SELECT missing FROM duckdb_keywords()"
        )
        .is_err()
    );
}

#[test]
fn cte_name_only_shadows_bare_relations() {
    let result = Session::default()
        .execute_one(
            "WITH duckdb_keywords AS (SELECT 'select' AS word)
         SELECT k.keyword_category FROM duckdb_keywords() k
         JOIN duckdb_keywords d ON k.keyword_name = d.word",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![text("reserved")]]);
}

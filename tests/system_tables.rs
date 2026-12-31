use pointer::{Session, Value};
use std::collections::BTreeMap;

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn profiling_definitions_include_unitless_metrics_and_optimizer_timings() {
    let mut db = Session::default();
    let result = db.execute_one("FROM duckdb_available_metrics()").unwrap();
    assert_eq!(
        result.names,
        ["metric_name", "metric_type", "description", "unit"]
    );
    let mut metrics = BTreeMap::new();
    for row in &result.rows {
        let [
            Value::Text(name),
            Value::Text(kind),
            Value::Text(description),
            Value::Text(unit),
        ] = row.as_slice()
        else {
            panic!("unexpected metric row: {row:?}");
        };
        assert!(
            metrics
                .insert(
                    name.as_str(),
                    (kind.as_str(), description.as_str(), unit.as_str())
                )
                .is_none()
        );
    }
    assert_eq!(metrics.len(), 108);
    assert_eq!(
        metrics["operator.extra_info"],
        ("map", "Unique operator metrics", "")
    );
    assert_eq!(
        metrics["optimizer.total_time"],
        ("double", "Time spent in all optimizers combined", "seconds")
    );
    assert!(metrics.contains_key("optimizer.row_number_rewriter"));
    assert!(!metrics.contains_key("optimizer.window_rewriter"));
    let mut timings = 0;
    for (name, fields) in metrics {
        if let Some(opt) = name.strip_prefix("optimizer.")
            && opt != "total_time"
        {
            let description = format!("Time spent in the {opt} optimizer");
            assert_eq!(fields, ("double", description.as_str(), "seconds"));
            timings += 1;
        }
    }
    assert_eq!(timings, 60);
}

#[test]
fn profiling_definitions_bind_and_filter_as_text() {
    let mut db = Session::default();
    db.execute_one("CREATE TABLE defs AS FROM duckdb_available_metrics() LIMIT 0")
        .unwrap();
    let columns = db.execute_one("DESCRIBE defs").unwrap();
    assert_eq!(columns.rows.len(), 4);
    assert!(columns.rows.iter().all(|row| row[1] == text("VARCHAR")));
    for (name, description) in [
        ("query.cpu_time", "CPU time spent on the query"),
        (
            "optimizer.mark_join_simplifier",
            "Time spent in the mark_join_simplifier optimizer",
        ),
    ] {
        let result = db
            .execute_one(&format!(
                "SELECT metric_name, metric_type, description, unit
             FROM duckdb_available_metrics() WHERE metric_name = '{name}'"
            ))
            .unwrap();
        assert_eq!(
            result.rows,
            [vec![
                text(name),
                text("double"),
                text(description),
                text("seconds")
            ]]
        );
    }
    assert!(db.execute_one("FROM duckdb_available_metrics(1)").is_err());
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

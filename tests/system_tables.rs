use pointer::{Session, Value};
use std::collections::BTreeMap;

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn optimizer_catalog_matches_duckdb() {
    let mut db = Session::default();
    let result = db.execute_one("SELECT * FROM duckdb_optimizers()").unwrap();
    assert_eq!(result.names, ["name"]);
    // SELECT * FROM duckdb_optimizers() on DuckDB 0a7e8df597.
    let expected = "expression_rewriter filter_pullup filter_pushdown empty_result_pullup
        cte_filter_pusher regex_range in_clause join_order deliminator unnest_rewriter
        unused_columns statistics_propagation common_subexpressions common_aggregate
        column_lifetime limit_pushdown row_group_pruner top_n top_n_window_elimination
        window_fusion build_side_probe_side compressed_materialization duplicate_groups
        reorder_filter sampling_pushdown join_filter_pushdown extension materialized_cte
        aggregate_function_rewriter late_materialization cte_inlining common_subplan
        join_elimination window_self_join window_join_pushdown projection_pullup
        outer_join_simplification window_rewriter partitioned_execution
        partial_aggregate_pushdown remote_pushdown grouping_sets type_pushdown
        scalar_fn_pushdown distinct_aggregate_rewrite aggregate_reuse
        duplicate_eliminated_domain case_to_filter_aggregate projection_placement
        redundant_order_keys disjunctive_join_rewriter redundant_order mark_join_simplifier
        self_join_aggregate scalar_aggregate_merge redundant_distinct
        set_operation_aggregate join_to_semi_join group_by_top_key constant_propagation";
    assert_eq!(
        result.rows,
        expected
            .split_ascii_whitespace()
            .map(|name| vec![text(name)])
            .collect::<Vec<_>>()
    );
    let filtered = db
        .execute_one("SELECT name FROM duckdb_optimizers() WHERE name='join_order'")
        .unwrap();
    assert_eq!(filtered.rows, [vec![text("join_order")]]);
    let windows = db
        .execute_one(
            "SELECT o.name FROM duckdb_optimizers() o WHERE o.name LIKE 'window%' ORDER BY name",
        )
        .unwrap();
    assert_eq!(
        windows.rows,
        [
            vec![text("window_fusion")],
            vec![text("window_join_pushdown")],
            vec![text("window_rewriter")],
            vec![text("window_self_join")],
        ]
    );
    assert!(db.execute_one("FROM duckdb_optimizers(1)").is_err());
    db.execute("CREATE TABLE optimizers AS FROM duckdb_optimizers() LIMIT 0")
        .unwrap();
    let schema = db.execute_one("DESCRIBE optimizers").unwrap();
    assert_eq!(schema.rows.len(), 1);
    assert_eq!(schema.rows[0][..2], [text("name"), text("VARCHAR")]);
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

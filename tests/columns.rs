use pointer::{Session, Value};

// DuckDB 0a7e8df597: inner SELECT of pivot/unpivot_unnamed_subquery.test.
#[test]
fn cast_columns_keeps_bound_names_and_types_without_a_table_alias() {
    let mut db = Session::default();
    let sql = "select cast(columns(*) as varchar) from (select 42 as col1, 'woot' as col2)";
    let result = db.execute_one(sql).unwrap();
    assert_eq!(result.names, ["col1", "col2"]);
    assert_eq!(
        result.rows,
        [vec![Value::Text("42".into()), Value::Text("woot".into())]]
    );
    let outer = db
        .execute_one(&format!("select col2,col1 from ({sql})"))
        .unwrap();
    assert_eq!(
        outer.rows,
        [vec![Value::Text("woot".into()), Value::Text("42".into())]]
    );
    let empty = db.execute_one(&format!("{sql} where false")).unwrap();
    assert_eq!(empty.names, result.names);
    assert!(empty.rows.is_empty());
}

#[test]
fn selectors_follow_visible_slot_order_and_keep_join_keys() {
    let mut db = Session::default();
    for (query, explicit) in [
        (
            "select columns('col*') from (select 1 as co,2 as dropped,3 as xcol3,4 as col1)",
            "select 1 co,3 xcol3,4 col1",
        ),
        (
            "select columns(['b','a','b']) from (select 1 a,2 b)",
            "select 1 a,2 b",
        ),
        (
            "select columns(t.*) from (select 1 a,2 b) t,(select 3 a) u",
            "select 1 a,2 b",
        ),
        (
            "select a,a_1,b from (select columns(*) from (select 1 a,2 b) t,(select 3 a) u)",
            "select 1 a,3 a_1,2 b",
        ),
        (
            "select columns(*)::varchar from (select 42 i,80 j) a full outer join (select 43 i,84 k) b using(i) order by 1",
            "select '42' i,'80' j,null k union all select '43',null,'84'",
        ),
        (
            "select columns(*) from (select 1 columns)",
            "select 1 as columns",
        ),
    ] {
        let actual = db.execute_one(query).unwrap();
        let expected = db.execute_one(explicit).unwrap();
        assert_eq!(actual.names, expected.names, "{query}");
        assert_eq!(actual.rows, expected.rows, "{query}");
    }
}

// Scalar and aggregate projections from parser/test_columns.test and columns_aliases.test.
#[test]
fn independent_items_expand_but_repeated_selectors_pair_by_slot() {
    let mut db = Session::default();
    db.execute_one("create table integers as select 42 i,84 j union all select 13,14")
        .unwrap();
    let result = db
        .execute_one("select columns(*) + columns(*), columns(* exclude (i)) + 1 from integers")
        .unwrap();
    assert_eq!(result.names, ["i", "j", "j"]);
    assert_eq!(
        result.rows[0],
        [Value::Int(84), Value::Int(168), Value::Int(85)]
    );
    let result = db.execute_one(r#"select min_i,min_j,max_i,max_j from (select min(columns(*)) as "min_\0",max(columns(*)) as "max_\0" from integers)"#).unwrap();
    assert_eq!(
        result.rows[0],
        [
            Value::Int(13),
            Value::Int(14),
            Value::Int(42),
            Value::Int(84)
        ]
    );
    let result = db.execute_one(r#"select min_a,min_b from (select min(columns('([a-z])\d+')) as "min_\1" from (select 4 a1,5 b2))"#).unwrap();
    assert_eq!(result.rows[0], [Value::Int(4), Value::Int(5)]);
}

#[test]
fn invalid_selectors_fail_even_without_rows() {
    let mut db = Session::default();
    assert!(db.execute_one("select columns(*)").is_err());
    for expr in [
        "columns('missing')",
        "columns('[')",
        "columns(* exclude a)",
        "columns(* exclude missing)",
        "columns(['a','missing'])",
        "columns(x.*)",
        "columns(*) + columns('a')",
        r#"columns(*) as "bad_\1""#,
    ] {
        let sql = format!("select {expr} from (select 1 a) t where false");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
}

#[test]
fn limits_apply_across_the_entire_projection_before_evaluation() {
    let mut db = Session::default();
    let source = (0..129)
        .map(|i| format!("1 as c{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let items = ["columns(*)"; 128].join(",");
    let sql = format!("select {items} from (select {source}) where false");
    assert_eq!(db.execute_one(&sql).unwrap_err(), "COLUMNS expansion limit");
}

#[test]
fn partial_aliases_precede_duplicate_suffixes() {
    let out = Session::default()
        .execute_one("select x_1 from (select columns(*) as x from (select 1 a,2 b,3 c)) t(y)")
        .unwrap();
    assert_eq!(out.rows, [vec![Value::Int(3)]]);
}

#[test]
fn expand_comparison_keys_alongside_aggregate_arguments() {
    let mut db = Session::default();
    let out = db.execute_one("select arg_min(columns(*),columns(*)),arg_min(a,columns(*)) from (values(1,4),(2,3)) t(a,b)").unwrap();
    assert_eq!(out.names, ["a", "b", "a", "b"]);
    assert_eq!(
        out.rows[0],
        [Value::Int(1), Value::Int(3), Value::Int(1), Value::Int(2)]
    );
}

#[test]
fn qualified_columns_reject_ambiguous_source_aliases() {
    let err = Session::default()
        .execute_one("select columns(t.*)::varchar from (select 1 a) t,(select 2 b) t")
        .unwrap_err();
    assert_eq!(err, "ambiguous table t");
}

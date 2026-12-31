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

// DuckDB 0a7e8df597, parser/test_columns.test and schema controls.
#[test]
fn replacements_feed_aggregates_and_keep_wrapped_output_names() {
    let mut db = Session::default();
    db.execute_one("create table integers as select 42 i,84 j union all select 13,14")
        .unwrap();
    let query = "select min(columns(* replace (i+j as i))) from integers";
    let result = db.execute_one(query).unwrap();
    assert_eq!(result.names, ["min((i + j))", "j"]);
    assert_eq!(result.rows, [vec![Value::Int(27), Value::Int(14)]]);
    let outer = db
        .execute_one(&format!(r#"select j, "min((i + j))" from ({query})"#))
        .unwrap();
    assert_eq!(outer.rows, [vec![Value::Int(14), Value::Int(27)]]);

    let result = db
        .execute_one(
            "select columns(* replace(i+j as i)) + columns(* replace(i+j as i)) from integers",
        )
        .unwrap();
    assert_eq!(result.names, ["((i + j) + (i + j))", "j"]);
    assert_eq!(
        result.rows,
        [
            vec![Value::Int(252), Value::Int(168)],
            vec![Value::Int(54), Value::Int(28)]
        ]
    );
}

#[test]
fn replacements_bind_original_inputs_in_visible_order() {
    let mut db = Session::default();
    db.execute_one("create table t as select 42 i,84 j")
        .unwrap();
    for (query, explicit) in [
        (
            "select columns(* replace a as a) from range(1) t1(a) join range(1) t2(a) using(a)",
            "select 0::bigint a",
        ),
        (
            "select columns(* replace (i+j) as i) from t",
            "select 126 i,84 j",
        ),
        (
            "select columns(* replace i+1 as i) from t full join (select 23 i,32 k) u using(i)",
            "select 43 i,84 j,null k union all select 24,null,32",
        ),
        (
            "select columns(* replace(i as j,j as i)) from t",
            "select 84 i,42 j",
        ),
        (
            "select columns(* exclude j replace(j as i)) from t",
            "select 84 i",
        ),
        (
            "select columns(* replace(cast(j as varchar) as i)) from t",
            "select '84' i,84 j",
        ),
        (
            "select columns(t.* replace(u.k as i)) from t,(select 23 i,32 k) u",
            "select 32 i,84 j",
        ),
        (
            "select columns(* replace(1 as i)) from t,(select 2 i,3 k) u",
            "select 1 i,84 j,3 k",
        ),
        (
            r#"select columns(* replace(i+j as i)) as "x_\0" from t"#,
            r#"select 126 as "x_\0",84 x_j"#,
        ),
        (
            r#"select columns(* replace(j as i)) as "x_\0" from t"#,
            "select 84 x_j,84 x_j",
        ),
    ] {
        let actual = db.execute_one(query).unwrap();
        let expected = db.execute_one(explicit).unwrap();
        assert_eq!(actual.names, expected.names, "{query}");
        assert_eq!(actual.rows, expected.rows, "{query}");
        let empty = db.execute_one(&format!("{query} where false")).unwrap();
        assert_eq!(empty.names, actual.names);
        assert!(empty.rows.is_empty());
    }
}

#[test]
fn replacements_validate_targets_and_expressions_before_evaluation() {
    let mut db = Session::default();
    db.execute_one("create table t as select 42 i,84 j")
        .unwrap();
    for expr in [
        "columns(* replace(missing as i))",
        "columns(* replace(j as missing))",
        "columns(* replace(j i))",
        "columns(* replace(j as i,1 as I))",
        "columns(* exclude i replace(j as i))",
        "columns(* replace(columns(*) as i))",
        "columns(* replace())",
        "columns(* replace(i as i))",
        "columns(t.* replace(1 as k))",
        "columns(* replace(1 as i))+columns(* replace(2 as i))",
    ] {
        let sql = format!("select {expr} from t,(select 1 i,2 k) u where false");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
}

#[test]
fn repeated_selectors_compare_syntax_not_runtime_values() {
    let mut db = Session::default();
    for (left, right) in [("0.0", "-0.0"), ("i in (select 1)", "i in (select 1+0)")] {
        let sql = format!(
            "select columns(* replace({left} as i)) = columns(* replace({right} as i)) from (select 1 i)"
        );
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            "different COLUMNS selectors in one expression"
        );
    }
    let result = db.execute_one("select columns(* replace(i in (select 0/0) as i)) and columns(* replace(i in (select 0/0) as i)) as both_false from (select 1 i)").unwrap();
    assert_eq!(result.rows, [vec![Value::Bool(false)]]);
}

#[test]
fn declared_names_are_disambiguated_before_regex_matching() {
    let mut db = Session::default();
    for (sql, names, values) in [
        (
            r#"select * from (select columns(*) as x from (select 1 a,2 b,3 c)) t(y)"#,
            &["y", "x", "x_1"][..],
            &["1", "2", "3"][..],
        ),
        (
            r#"select columns('^C')::varchar from (select 42 Col1,13 Col2)"#,
            &["Col1", "Col2"][..],
            &["42", "13"][..],
        ),
        (
            r#"select columns(*)::varchar from (select 42 Col1,13 Col2)"#,
            &["Col1", "Col2"][..],
            &["42", "13"][..],
        ),
        (
            r#"select columns('^a$') from (select 1 a, 2 a)"#,
            &["a"][..],
            &["1"][..],
        ),
        (
            r#"select columns(*) from (select 1 a,2 a,3 a_1)"#,
            &["a", "a_1", "a_1_1"][..],
            &["1", "2", "3"][..],
        ),
        (
            r#"select columns('col([12])') as "Item_\1" from (select 1 col1,2 col2)"#,
            &["Item_1", "Item_2"][..],
            &["1", "2"][..],
        ),
        (
            r#"select columns(*) from (select 1 as "A",2 as "a")"#,
            &["A", "a_1"][..],
            &["1", "2"][..],
        ),
        (
            r#"select a_1 from (select columns(*) from (select 1 a,2 a))"#,
            &["a_1"][..],
            &["2"][..],
        ),
    ] {
        let out = db.execute_one(sql).unwrap();
        assert_eq!(out.names, names, "{sql}");
        assert_eq!(out.rows.len(), 1);
        assert_eq!(
            out.rows[0]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            values,
            "{sql}"
        );
    }
    assert!(
        db.execute_one("select columns('^c')::varchar from (select 42 Col1,13 Col2)")
            .is_err()
    );
}

#[test]
fn replacement_targets_fold_for_lookup_but_keep_declared_spelling() {
    let mut db = Session::default();
    for (sql, names, values) in [
        (
            "select columns(* replace(123 as A_1)) from (select 1 A,2 a,3 a_1)",
            vec!["A", "A_1", "a_1_1"],
            vec![1, 123, 3],
        ),
        (
            "select columns(* replace(123 as a)) from (select 1 A,2 B) t,(select 3 a,4 D) u",
            vec!["a", "B", "D"],
            vec![123, 2, 4],
        ),
        (
            "select columns(* replace(B as A)) from (select 1 a,2 B)",
            vec!["A", "B"],
            vec![2, 2],
        ),
        (
            "select min(columns(* replace(A+B as a))) from (select 1 a,2 B)",
            vec!["min((A + B))", "B"],
            vec![3, 2],
        ),
    ] {
        let out = db.execute_one(sql).unwrap();
        assert_eq!(out.names, names, "{sql}");
        assert_eq!(
            out.rows,
            [values.into_iter().map(Value::Int).collect::<Vec<_>>()],
            "{sql}"
        );
    }
}

#[test]
fn create_as_suffixes_case_collisions_before_storing_columns() {
    let mut db = Session::default();
    db.execute_one("create table t as select columns(*) as X,2 x from (select 1 a)")
        .unwrap();
    let out = db.execute_one("select columns(*) from t").unwrap();
    assert_eq!(out.names, ["X", "x_1"]);
    let out = db.execute_one("select x,x_1 from t").unwrap();
    assert_eq!(out.rows, [vec![Value::Int(1), Value::Int(2)]]);
}

#[test]
fn stored_alias_collisions_bind_filters_independently_of_projection() {
    let mut db = Session::default();
    db.execute_one("create table t as select 1 a,2 b,3 b_1")
        .unwrap();
    for projection in ["*", "columns(*)"] {
        let sql = format!("select {projection} from t s(b) where b_1 = ");
        let out = db.execute_one(&format!("{sql}2")).unwrap();
        assert_eq!(out.names, ["b", "b_1", "b_1_1"]);
        assert_eq!(
            out.rows,
            [vec![Value::Int(1), Value::Int(2), Value::Int(3)]]
        );
        assert!(db.execute_one(&format!("{sql}3")).unwrap().rows.is_empty());
    }
}

#[test]
fn stored_aliases_are_disambiguated_before_matching() {
    let mut db = Session::default();
    db.execute_one("create table t as select 1 a,2 b").unwrap();
    let out = db
        .execute_one("select columns(*) from t s(Jan,jan)")
        .unwrap();
    assert_eq!(out.names, ["Jan", "jan_1"]);
    assert_eq!(out.rows, [vec![Value::Int(1), Value::Int(2)]]);
    let out = db
        .execute_one("select columns('^jan_1$') from t s(Jan,jan)")
        .unwrap();
    assert_eq!(out.names, ["jan_1"]);
    assert_eq!(out.rows, [vec![Value::Int(2)]]);
    let out = db.execute_one("select columns(*) from t s(B)").unwrap();
    assert_eq!(out.names, ["B", "b_1"]);
    assert_eq!(
        db.execute_one("select columns(*) from t").unwrap().names,
        ["a", "b"]
    );
}

#[test]
fn table_copy_preserves_the_suffixed_columns_spelling() {
    let mut db = Session::default();
    db.execute_one("create table t as select 1 a,2 Jan")
        .unwrap();
    for projection in ["*", "jan,jan_1"] {
        db.execute_one(&format!(
            "create table u as select {projection} from t s(jan)"
        ))
        .unwrap();
        let out = db.execute_one("select columns('^J') from u").unwrap();
        assert_eq!(out.names, ["Jan_1"]);
        assert_eq!(out.rows, [vec![Value::Int(2)]]);
        db.execute_one("drop table u").unwrap();
    }
}

#[test]
fn expanded_positions_do_not_fold_away_matching_scalar_inputs() {
    let out = Session::default().execute_one("select (select 42) from (select columns(*),0 from (select 1 a,2 b)) t(x,y,z) where y=2").unwrap();
    assert_eq!(out.rows, [vec![Value::Int(42)]]);
}

#[test]
fn expanded_source_shadows_rank_alias() {
    let out = Session::default().execute_one(r#"select row_number() over () as rn from (select columns(*) as "\0" from (select 1 rn)) qualify rn=1"#).unwrap();
    assert_eq!(out.rows, [vec![Value::Int(1)]]);
}

#[test]
fn exists_tracks_expanded_sort_keys_and_qualify_aliases() {
    let mut db = Session::default();
    let err = db.execute_one("select exists(select columns(*),(select a from (values(1),(2)) s(a)) from (select 1 x,2 y) order by 3 limit 1)").unwrap_err();
    assert!(err.contains("More than one row"), "{err}");
    let out = db.execute_one(r#"select exists(select columns(*)+(select 1) as "v_\0",row_number() over () as rn from (select 1 a) qualify v_a=2)"#).unwrap();
    assert_eq!(out.rows, [vec![Value::Bool(true)]]);
}

#[test]
fn constant_prefix_before_expansion_can_reject_all_rows() {
    let mut db = Session::default();
    let out = db.execute_one("select (select 1 union all select 2) from (select 0 z,columns(*) as x from (select 1 a)) where z=1").unwrap();
    assert!(out.rows.is_empty());
}

#[test]
fn fixed_expansion_alias_does_not_force_unused_rank_keys() {
    let out = Session::default().execute_one("select row_number() over (order by x) as rn from (select cast(columns(*) as int) as x from (select 'bad' a)) qualify rn=1").unwrap();
    assert_eq!(out.rows, [vec![Value::Int(1)]]);
}

#[test]
fn expanded_random_streams_are_independent_on_the_same_connection() {
    let mut db = Session::default();
    db.execute("set threads=1; select setseed(0.42)").unwrap();
    let out = db
        .execute_one("select columns(*) + random() from (select 0 a,0 b)")
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Value::Real(0.747204143391125),
            Value::Real(0.44176862017860546)
        ]]
    );
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Value::Real(0.18256470778688086)]]
    );
    db.execute_one("select setseed(columns(*)) from (select 0.1 a,0.42 b)")
        .unwrap();
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Value::Real(0.747204143391125)]]
    );
}

#[test]
fn compact_rows_keep_declared_names_in_scans_and_pages() {
    let mut db = Session::default();
    db.execute(
        "create table s as select i from range(3) r(i);
                create table t(Id bigint, Txt varchar);
                insert into t select i,concat('n',i) from s",
    )
    .unwrap();
    let out = db
        .execute_one("select columns('^I') from t order by 1")
        .unwrap();
    assert_eq!(out.names, ["Id"]);
    assert_eq!(
        out.rows,
        [
            vec![Value::BigInt(0)],
            vec![Value::BigInt(1)],
            vec![Value::BigInt(2)]
        ]
    );
    let page = db
        .execute_one("select columns('^T') from (select * from t limit 1 offset 1)")
        .unwrap();
    assert_eq!(page.names, ["Txt"]);
    assert_eq!(page.rows, [vec![Value::Text("n1".into())]]);
}

#[test]
fn expanded_division_uses_the_prepared_mode() {
    let mut db = Session::default();
    let sql = "select columns(*) / 2 from (select 7 a,9 b)";
    db.execute(&format!(
        "set integer_division=true; prepare p as {sql}; set integer_division=false"
    ))
    .unwrap();
    assert_eq!(
        db.execute_one("execute p").unwrap().rows,
        [vec![Value::Int(3), Value::Int(4)]]
    );
    assert_eq!(
        db.execute_one(sql).unwrap().rows,
        [vec![Value::Real(3.5), Value::Real(4.5)]]
    );
}

#[test]
fn expanded_weighted_averages_bind_both_arguments() {
    let out = Session::default()
        .execute_one(
            "select weighted_avg(a,columns(*)),wavg(columns(*),b) from (values(1,3),(3,1)) t(a,b)",
        )
        .unwrap();
    assert_eq!(out.names, ["a", "b", "a", "b"]);
    assert_eq!(
        out.rows,
        [vec![
            Value::Real(2.5),
            Value::Real(1.5),
            Value::Real(1.5),
            Value::Real(2.5)
        ]]
    );
}

#[test]
fn scalar_order_keys_can_reference_expanded_aliases() {
    let out = Session::default()
        .execute_one(r#"select columns(*) as "v_\0" from (values(1,3),(3,1)) t(a,b) order by -v_a"#)
        .unwrap();
    assert_eq!(out.names, ["v_a", "v_b"]);
    assert_eq!(
        out.rows,
        [
            vec![Value::Int(3), Value::Int(1)],
            vec![Value::Int(1), Value::Int(3)]
        ]
    );
}

#[test]
fn fdiv_expands_under_floor() {
    let out = Session::default()
        .execute_one("select fdiv(columns(*),2) from (select 7 a,9 b)")
        .unwrap();
    assert_eq!(out.names, ["a", "b"]);
    assert_eq!(out.rows, [vec![Value::Real(3.0), Value::Real(4.0)]]);
}

#[test]
fn exists_ignores_expanded_scalars_unrelated_to_sort_keys() {
    let mut db = Session::default();
    for alias in ["", "as x", r#"as "v_\0""#] {
        let sql = format!(
            "select exists(select columns(*)+(select 1 union all select 2) {alias} from (select 1 a) order by -a limit 1)"
        );
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            [vec![Value::Bool(true)]]
        );
    }
}

#[test]
fn exists_keeps_scalars_for_qualified_generated_aliases() {
    let mut db = Session::default();
    for key in ["alias.a", "-alias.a"] {
        let sql = format!(
            "select exists(select columns(*)+(select 1 union all select 2) from (select 1 a) order by {key} limit 1)"
        );
        let err = db.execute_one(&sql).unwrap_err();
        assert!(err.contains("More than one row"), "{err}");
    }
}

#[test]
fn scoped_ctes_preserve_selector_names_and_expand_recursive_steps() {
    let mut db = Session::default();
    let out = db
        .execute_one("with t as (select 1 Col1,2 Col2) select columns('^C') from t")
        .unwrap();
    assert_eq!(out.names, ["Col1", "Col2"]);
    let out = db
        .execute_one("with t(Jan,jan) as (select 1,2) select columns('^jan_1$') from t")
        .unwrap();
    assert_eq!(out.rows, [vec![Value::Int(2)]]);
    let out = db.execute_one("with recursive t(a) as (select 1 union all select columns(*)+1 from t where a<3) select * from t").unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Value::Int(1)],
            vec![Value::Int(2)],
            vec![Value::Int(3)]
        ]
    );
}

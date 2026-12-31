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
fn create_as_suffixes_case_collisions_before_storing_columns() {
    let mut db = Session::default();
    db.execute_one("create table t as select columns(*) as X,2 x from (select 1 a)")
        .unwrap();
    let out = db.execute_one("select columns(*) from t").unwrap();
    assert_eq!(out.names, ["X", "x_1"]);
    let out = db.execute_one("select x,x_1 from t").unwrap();
    assert_eq!(out.rows, [vec![Value::Int(1), Value::Int(2)]]);
}

// DuckDB 0a7e8df597: RENAME changes labels, not the slots selected by USING.
#[test]
fn rename_keeps_visible_and_qualified_join_slots_separate() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select columns(* rename (l.a as Shared, r.a as hidden)), \
                columns(l.* rename a as lhs), columns(r.* rename r.a as rhs) \
         from (select 1 a,2 b) l full outer join (select 3 a,4 c) r using(a) order by 1",
        )
        .unwrap();
    assert_eq!(out.names, ["Shared", "b", "c", "lhs", "b", "rhs", "c"]);
    use Value::{Int, Null};
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(2), Null, Int(1), Int(2), Null, Null],
            vec![Int(3), Null, Int(4), Null, Null, Int(3), Int(4)],
        ]
    );
    let out = db
        .execute_one(
            "select columns(* rename a as b) from range(1) t1(a) join range(1) t2(a) using(a)",
        )
        .unwrap();
    assert_eq!(out.names, ["b"]);
    assert_eq!(out.rows, [vec![Value::BigInt(0)]]);
}

#[test]
fn rename_matches_original_inputs_and_allows_duplicate_outputs() {
    let mut db = Session::default();
    let sql = "select columns(* rename (t.a as first_name, T.A as X, u.a as x, unused as z,)) \
               from (select 1 a) t, (select 2 a) u";
    let out = db.execute_one(sql).unwrap();
    assert_eq!(out.names, ["X", "x"]);
    let outer = db
        .execute_one(&format!("select x_1,x from ({sql})"))
        .unwrap();
    assert_eq!(outer.rows, [vec![Value::Int(2), Value::Int(1)]]);
    let out = db
        .execute_one(
            r#"select columns(* rename ("t.t"."a.b" as "new.name", b as "a.b"))
           from (select 1 "a.b", 2 b) "t.t" where false"#,
        )
        .unwrap();
    assert_eq!(out.names, ["new.name", "a.b"]);
    assert!(out.rows.is_empty());
    let out = db
        .execute_one(
            r#"select columns(* rename ('A' as x, 't.a' as y)) from (select 1 a, 2 "t.a") t"#,
        )
        .unwrap();
    assert_eq!(out.names, ["x", "y"]);
}

#[test]
fn rename_only_labels_bare_unaliased_projections() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            r#"select columns(* exclude b rename a as B), columns(* rename a as x)::int,
                  columns(* rename a as x) as "prefix_\0",
                  columns(* rename a as x)+columns(* rename A as X)
           from (select 1 A,2 b)"#,
        )
        .unwrap();
    assert_eq!(out.names, ["B", "A", "b", "prefix_A", "prefix_b", "A", "b"]);
    for expr in [
        "columns(* exclude a rename t.a as x)",
        "columns(* rename a x)",
        "columns(* rename 't'.a as x)",
        "columns(* rename t.'a' as x)",
        "columns(* rename a as 'x')",
        "columns(* rename a as x)+columns(* rename a as y)",
    ] {
        let sql = format!("select {expr} from (select 1 a,2 b) t where false");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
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

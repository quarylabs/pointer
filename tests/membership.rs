use pointer::{Session, Value::*};

#[test]
fn recursive_row_membership_refreshes_the_query_each_iteration() {
    let out = Session::default()
        .execute_one(
            "with recursive r(i) as (
                select 1 union all
                select i+1 from r where i<3 and (i,1) in (
                    with t as (select i from r) select i,1 from t
                )
            ) select * from r order by i",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1)], vec![Int(2)], vec![Int(3)]]);
}

#[test]
fn only_in_can_continue_an_ungrouped_predicate_chain() {
    let mut db = Session::default();
    for expr in [
        "1 BETWEEN 0 AND 2 IN (TRUE)",
        "1 NOT BETWEEN 0 AND 2 NOT IN [TRUE]",
        "'1' LIKE '1' IN (TRUE)",
        "'a' NOT ILIKE 'A' IN (SELECT TRUE)",
        "1 IN (1) LIKE 'true' ESCAPE '' IN (TRUE)",
        "'a' ~~ 'a' NOT IN (FALSE)",
        "1 BETWEEN 0 AND 2 LIKE 'true'",
        "'a' LIKE 'a' BETWEEN FALSE AND TRUE",
    ] {
        let err = db.execute_one(&format!("SELECT {expr}")).unwrap_err();
        assert!(err.starts_with("Parser Error:"), "{expr}: {err}");
    }
    for sql in [
        "SELECT 1 IN (1) LIKE 'true'",
        "SELECT (1 IN (1) LIKE 'true' ESCAPE '') IN (TRUE)",
        "SELECT i IN (1) LIKE 'true' FROM (VALUES (1)) t(i) WHERE FALSE",
    ] {
        let err = db.execute_one(sql).unwrap_err();
        assert!(err.starts_with("Binder Error:"), "{sql}: {err}");
    }
    let result = db
        .execute_one(
            "SELECT (1 BETWEEN 0 AND 2) IN (TRUE),
                    ('1' LIKE '1') NOT IN (FALSE),
                    like_escape('a', 'a', '') IN (TRUE),
                    1 IN (1) IN (TRUE) BETWEEN FALSE AND TRUE,
                    'a' LIKE 'a' ESCAPE '' = TRUE,
                    1 BETWEEN 0 AND 2 AND 1 IN (1)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true); 6]]);
}

#[test]
fn null_tests_end_predicates_even_through_casts() {
    let mut db = Session::default();
    for expr in [
        "1 BETWEEN 1 AND 2 IS NULL IN (true)",
        "1 BETWEEN 1 AND 2 IS NULL NOT IN (true)",
        "1 NOT BETWEEN 1 AND 2 IS NULL IN (true)",
        "1 NOT BETWEEN 1 AND 2 IS NULL NOT IN (true)",
        "1 IS NULL::boolean IN (false)",
        "1 IS NOT NULL::boolean IN (true)",
        "1 IS NULL::int + 1 IN (1)",
        "'a' LIKE 'a' IS NULL IN (false)",
    ] {
        let err = db.execute_one(&format!("SELECT {expr}")).unwrap_err();
        assert!(err.starts_with("Parser Error:"), "{expr}: {err}");
    }
    let result = db
        .execute_one(
            "SELECT (1 IS NULL)::boolean IN (false),
                    (1 BETWEEN 1 AND 2 IS NULL) IN (false),
                    1 BETWEEN 1 AND 2 IS NULL = true IN (false),
                    1 IS NULL OR 2 IN (2)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true); 4]]);
}

#[test]
fn membership_values_keep_fitting_literals_narrow_before_string_conversion() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select 1 in (values (1::tinyint), (0), ('128'))")
            .unwrap_err(),
        "integer out of range"
    );
    assert_eq!(
        db.execute_one("select 1 in (values (1::tinyint), (128), ('128'))")
            .unwrap()
            .rows,
        [vec![Bool(true)]]
    );
}

#[test]
fn ordered_aggregate_preserves_narrow_values_with_membership_filter() {
    let result = Session::default()
        .execute_one(
            "select first(x order by k) filter (where x in (values (1::smallint), (0)))
             from (values (0::tinyint, 2), (1::tinyint, 1), (2::tinyint, 0)) t(x,k)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![TinyInt(1)]]);
}

#[test]
fn tuple_membership_uses_three_valued_logic() {
    let result = Session::default()
        .execute_one(
            "select i in (null, 1, 1), i not in (1, null),
                i in (1, 3), i not in (1, 3), i in (null) is null
         from (values (1), (2), (null)) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Bool(true), Bool(false), Bool(true), Bool(false), Bool(true)],
            vec![Null, Null, Bool(false), Bool(true), Bool(true)],
            vec![Null, Null, Null, Null, Bool(true)],
        ]
    );
}

#[test]
fn literal_lists_ignore_null_elements_but_not_null_probes() {
    let result = Session::default()
        .execute_one("select 1 in [null, 1], 2 not in [null, 1], null in [1], 1 in [], 1 not in []")
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Bool(true), Bool(true), Null, Bool(false), Bool(true)]]
    );
}

#[test]
fn comparisons_share_a_type_across_all_operands() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select 1 in ('1.4', 2.5), '01' in (1, 2), '01' in ('1', '2'),
                true in (0, 1), 'NaN'::double in ('NaN'::double), -0.0 in (0)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Bool(false),
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(true),
            Bool(true)
        ]]
    );
    assert_eq!(
        db.execute_one("select 1 in (1, 'bad')").unwrap().rows,
        [vec![Bool(true)]]
    );
    assert!(db.execute_one("select 1 in ('bad', 1)").is_err());
    assert!(
        db.execute_one("select i in (1, 'bad') from (values (1)) t(i)")
            .is_err()
    );
}

#[test]
fn membership_binds_both_sides_in_joins_and_groups() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select a.i + 1 in (a.i, 2) from range(4) a(i)
         semi join range(2) b(j) on a.i in (b.j, b.j + 1)
         where a.i not in (0) and true = a.i in (1, 2)
         group by a.i order by 1",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(false)], vec![Bool(true)]]);
    for sql in [
        "select i in (j) from (values (1,2)) t(i,j) group by i",
        "select i in (1, missing) from range(0) t(i)",
        "select 1 in (values (null::float), (false), (1))",
        "select 1 in (values (true), (null::double), (2))",
        "select 1 not in (1,,2)",
        "select 1 in (select 1, 2 where false)",
        "select i in (select t.i) from range(2) t(i)",
        "select 1 in (select '1'::varchar)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn subqueries_distinguish_empty_inputs_from_nulls() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select null in (select 1 where false), null not in (select 1 where false),
                null in (select 1), 1 in (values (null), (1)), 2 not in (values (1), (null)),
                2 in (select i from range(4) t(i) where i in (select 2))",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Bool(false),
            Bool(true),
            Null,
            Bool(true),
            Null,
            Bool(true)
        ]]
    );
}

#[test]
fn row_subqueries_only_propagate_null_for_compatible_rows() {
    let mut db = Session::default();
    db.execute(
        "create table table1(x integer, y integer);
         insert into table1 values (null, 2), (1, null);
         create table table2(i integer);
         insert into table2 values (1), (2), (3);",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select (x, y) in (select i, i + 1 from table2) from table1")
            .unwrap()
            .rows,
        [vec![Null], vec![Null]]
    );
    let result = db
        .execute_one(
            "select (x,y) in (values (9,null),(8,2)), row(x,y) not in (values (9,null),(8,2)),
                (x,y) in (select 1,2 where false)
         from (values (1,2),(null,2),(9,1),(null,null),(8,2),(8,null),(1,null)) t(x,y)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Bool(false), Bool(true), Bool(false)],
            vec![Null, Null, Bool(false)],
            vec![Null, Null, Bool(false)],
            vec![Null, Null, Bool(false)],
            vec![Bool(true), Bool(false), Bool(false)],
            vec![Null, Null, Bool(false)],
            vec![Bool(false), Bool(true), Bool(false)],
        ]
    );
    assert_eq!(
        db.execute_one("select (1,2) in (values (1,null),(1,2)), (1,null) not in (select 2,2)")
            .unwrap()
            .rows,
        [vec![Bool(true), Bool(true)]]
    );
}

#[test]
fn values_column_can_start_a_row_probe() {
    let result = Session::default()
        .execute_one(
            r#"select (values,x) in (select 1,2), (values+1,x) in (values (2,2))
               from (values (1,2)) t("values",x)"#,
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true), Bool(true)]]);
}

#[test]
fn row_membership_can_nest_with_scalar_and_exists_inputs() {
    let result = Session::default()
        .execute_one(
            "select ((select 1), (select 2)) in (select 1, (select 2)),
                    row((select 1 where false), 2) not in (values (1, 2)),
                    exists(select 1 where (1, 2) in (select 1, 2)),
                    (select (1, 2) in (select 1, null))",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true), Null, Bool(true), Null]]);
}

#[test]
fn nullable_probes_require_the_same_candidate_for_every_known_field() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select (a,b,c,d) in (values (1,2,3,4),(2,3,4,5),(1,3,5,null),(2,2,4,null))
         from (values (1,null,4,4),(1,null,3,4),(1,null,5,9),
                      (1,2,null,9),(1,3,5,9),(2,3,4,5)) t(a,b,c,d)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Bool(false)],
            vec![Null],
            vec![Null],
            vec![Bool(false)],
            vec![Null],
            vec![Bool(true)]
        ]
    );
}

#[test]
fn disjoint_nullable_rows_are_decisively_unequal() {
    let mut db = Session::default();
    for (probe, candidate) in [
        ("i,1", "j+10000,null::int"),
        ("i,null::int", "j+10000,1"),
        ("i,null::int,2", "j+10000,1,null::int"),
    ] {
        let sql = format!(
            "select count(*) from range(10000) l(i)
             where ({probe}) not in (select {candidate} from range(10000) r(j))"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![BigInt(10000)]]);
    }
}

#[test]
fn row_subqueries_bind_each_field_and_check_width_before_lookup() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select ('01', 'x', 9007199254740993) in (select 1,'x',9007199254740993),
                    (true, 9007199254740993) in (select 1,9007199254740992)",
        )
        .unwrap()
        .rows,
        [vec![Bool(true), Bool(false)]]
    );
    for sql in [
        "select (1,2) in (select 1 where false)",
        "select row(1) in (1)",
        "select (1,2) in (select 1,2,3)",
        "select (1,2) in (select 1,'2'::varchar)",
        "select (1,missing) in (select 1,2)",
        "select (x,y) in (select 1,2) from (values (1,2)) t(x,y) group by x",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn quantified_rows_compare_lexicographically_with_nulls_last() {
    let out = Session::default()
        .execute_one(
            "select row(0, null) < any(select 1, null),
                (null, 1) < all(values (null, 2), (null, 1)),
                (1, 2, 3) >= all(values (1, 2, 3), (0, 3, 4)),
                (1, null) > any(values (1, null), (1, 3)),
                (1, 3) <= any(values (1, 3), (1, 2)),
                (1, 3) > all(values (0, 4), (1, 4)),
                (null, 1) < all(select 1, 2 where false),
                (1, 2) >= any(select 1, 2 limit 0)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(false)
        ]]
    );
}

#[test]
fn quantified_row_mismatch_overrides_unknown() {
    let out = Session::default()
        .execute_one(
            "select (x,y) <> any(values (1,null::int),(1,2)),
                (x,y) = all(values (1,null::int),(1,2)),
                (x,y) = any(values (1,null::int),(1,2)),
                (x,y) <> all(values (1,null::int),(1,2)),
                (x,y) != any(select 1,2 where false)
         from (values (1,2),(null,3),(2,null)) t(x,y)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Null, Null, Bool(true), Bool(false), Bool(false)],
            vec![Bool(true), Bool(false), Null, Null, Bool(false)],
            vec![
                Bool(true),
                Bool(false),
                Bool(false),
                Bool(true),
                Bool(false)
            ],
        ]
    );
}

#[test]
fn unequal_rows_ignore_variation_in_null_probe_fields() {
    let out = Session::default()
        .execute_one(
            "select (1,2) <> any(values (1,2),(1,3)),
                (1,null) <> any(values (1,2),(1,3)),
                (null,2) = all(values (1,2),(1,3)),
                (null,2) = all(select 1,3 where false)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Null, Bool(false), Bool(true)]]);
}

#[test]
fn quantified_rows_check_types_and_arity_before_lookup() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select (1::int, 2::int) <> any(select 1::bigint, 3::bigint),
                ('01', 2) = any(select 1, 2)"
        )
        .unwrap()
        .rows,
        [vec![Bool(true); 2]]
    );
    for sql in [
        "select (1,2) > any(select 1 where false)",
        "select (1,2) = all(select 1,2,3)",
        "select ('1',2) <> any(select 1,2)",
        "select (1,2) < all(select '1'::varchar,2)",
        "select (1,2) <> any(select x,2) from (values (1)) t(x)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn correlated_row_inputs_fail_before_prepared_statement_registration() {
    let mut db = Session::default();
    db.execute("create table outer_t(i int); create table rhs(x int,y int)")
        .unwrap();
    for sql in [
        "select i, (1,10) <> any(select x,y from (values (1,null::int),(2,20)) t(x,y) where x=i) from (values (1),(2),(3)) outer_t(i) order by i",
        "select row(a,b) <> any(select s from (values (1,row(1,null::int))) rhs(k,s) where k=lhs.a) from (values (1,1)) lhs(a,b)",
        "select (1,2) in (select x,y from rhs where x=i) from outer_t",
        "select (1,2) not in (select x,o.i from rhs) from outer_t o",
        "select (1,2) < all(select x,y from rhs where x=o.i) from outer_t o",
        "select (1,2) = any(select a.suggestion_start,2) from sql_auto_complete('sel') a",
        "select (1,2) in (select suggestion_start,o.i from sql_auto_complete('sel')) from outer_t o",
    ] {
        for statement in [sql.to_owned(), format!("prepare p as {sql}")] {
            assert_eq!(
                db.execute_one(&statement).unwrap_err(),
                "Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported"
            );
        }
        assert_eq!(
            db.execute_one("execute p").unwrap_err(),
            "unknown prepared statement"
        );
    }
}

#[test]
fn later_union_outputs_shadow_outer_sort_names() {
    let mut db = Session::default();
    for branch in [
        "select 3 as z,4",
        "select z,4 from (values(3)) t(z)",
        "(select 3 as a,4 union all select 5 as z,6)",
    ] {
        let sql = format!(
            "select (1,2) in (select 1 as x,2 union all {branch} order by z) from (values(0)) o(z)"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Bool(true)]]);
        db.execute_one(&format!("prepare p as {sql}")).unwrap();
        assert_eq!(
            db.execute_one("execute p").unwrap().rows,
            [vec![Bool(true)]]
        );
    }
}

#[test]
fn generated_sort_labels_do_not_hide_outer_columns() {
    let mut db = Session::default();
    let sql = "select (1,2) in (select 1 as expr0,2 order by expr0 + 1) from (values(1)) o(expr0)";
    db.execute_one(&format!("prepare p as {sql}")).unwrap();
    for key in ["expr0", "expr0 + 1"] {
        let sql = format!("select (1,2) in (select 1,2 order by {key}) from (values(1)) o(expr0)");
        for statement in [format!("prepare p as {sql}"), sql] {
            assert_eq!(
                db.execute_one(&statement).unwrap_err(),
                "Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported"
            );
        }
        assert_eq!(
            db.execute_one("execute p").unwrap().rows,
            [vec![Bool(true)]]
        );
    }
}

#[test]
fn nested_sort_and_page_correlations_fail_before_registration() {
    let mut db = Session::default();
    db.execute_one("prepare p as select 42").unwrap();
    for clause in ["order by o.i", "order by i", "limit o.i", "offset o.i"] {
        let sql = format!("select (1,2) in (select (select 1 {clause}),2) from (values(1)) o(i)");
        let expected = if clause.starts_with("order") {
            "Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported"
        } else {
            "Binder Error: Correlated columns not supported in LIMIT/OFFSET"
        };
        for statement in [format!("prepare p as {sql}"), sql] {
            assert_eq!(db.execute_one(&statement).unwrap_err(), expected);
        }
        assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(42)]]);
    }
}

#[test]
fn scalar_sort_keys_do_not_leak_into_join_scope() {
    let mut db = Session::default();
    let sql = "select (1,2) in (
        select x,2 from (values(1)) l(x)
        join (values(1)) r(y) on x=(select 1 as z order by z)
        cross join (values(1)) s(z)
    ) from (values(0)) o(z)";
    assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Bool(true)]]);
    db.execute_one(&format!("prepare p as {sql}")).unwrap();
    assert_eq!(
        db.execute_one("execute p").unwrap().rows,
        [vec![Bool(true)]]
    );
}

#[test]
fn qualified_join_reference_survives_an_unknown_sibling_schema() {
    let mut db = Session::default();
    db.execute_one("prepare p as select 42").unwrap();
    for source in ["pragma_database_size()", "read_csv('missing.csv')"] {
        let sql = format!(
            "prepare p as select x from (values(1)) l(x) semi join {source} d on (1,2) in (select l.x,2)"
        );
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            "Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported"
        );
        assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(42)]]);
    }
}

#[test]
fn row_correlation_uses_join_predicate_scope() {
    let mut db = Session::default();
    for (kind, expected) in [("semi", true), ("anti", false)] {
        let join = format!("(values(1)) l(x) {kind} join (values(1)) r(y)");
        let sql = format!("select (1,2) in (select x,2 from {join} on x=y) from (values(0)) o(y)");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Bool(expected)]]);
        db.execute_one(&format!("prepare p as {sql}")).unwrap();
        let invalid = format!("select x from {join} on (1,2) in (select r.y,2)");
        for statement in [invalid.clone(), format!("prepare p as {invalid}")] {
            assert_eq!(
                db.execute_one(&statement).unwrap_err(),
                "Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported"
            );
        }
        assert_eq!(
            db.execute_one("execute p").unwrap().rows,
            [vec![Bool(expected)]]
        );
    }
}

#[test]
fn row_cte_wildcards_follow_join_visibility() {
    let mut db = Session::default();
    for (projection, join, condition, name) in [
        ("*", "join", "using(x)", "expr1"),
        ("a.*, b.*", "join", "using(x)", "expr2"),
        ("*", "semi join", "using(x)", "expr1"),
        ("*", "natural join", "", "expr1"),
    ] {
        let sql = format!(
            "select (1,2) in (with rhs as (
            select {projection},2 from (values(1)) a(x) {join} (values(1)) b(x) {condition}
        ) select 1,{name} from rhs) from (values(3)) o({name})"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Bool(true)]]);
        db.execute_one(&format!("prepare p as {sql}")).unwrap();
        assert_eq!(
            db.execute_one("execute p").unwrap().rows,
            [vec![Bool(true)]]
        );
    }
}

#[test]
fn row_comparison_resolves_ctes_before_stored_tables() {
    let mut db = Session::default();
    db.execute_one("create table rhs(z int)").unwrap();
    assert_eq!(db.execute_one("with rhs as (select 1 as i) select (1,2) = any(select i,2 from rhs) from (values(1)) o(i)").unwrap().rows, [vec![Bool(true)]]);
    for sql in [
        "select (1,2) = any(with rhs as (select 1 as i) select i,2 from rhs) from (values(1)) o(i)",
        "select (1,2) in (with rhs(i) as (values(1)) select i,2 from rhs) from (values(1)) o(i)",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Bool(true)]]);
        db.execute_one(&format!("prepare p as {sql}")).unwrap();
        assert_eq!(
            db.execute_one("execute p").unwrap().rows,
            [vec![Bool(true)]]
        );
    }
    assert_eq!(db.execute_one("prepare p as select (1,2) in (with rhs as (select 1 as i) select z,2 from rhs) from (values(1)) o(z)").unwrap_err(),
        "Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported");
}

#[test]
fn declared_csv_columns_bind_without_reading_the_file_at_prepare() {
    let mut db = Session::default();
    db.execute_one("prepare p as select 42").unwrap();
    let csv = "read_csv('missing.csv',columns={'i':'INTEGER'})";
    for sql in [
        format!("select (1,2) in (select c.i,2) from {csv} c"),
        format!("select (1,2) = any(select i,o.j from {csv}) from (values(1)) o(j)"),
    ] {
        assert_eq!(
            db.execute_one(&format!("prepare p as {sql}")).unwrap_err(),
            "Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported"
        );
        assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(42)]]);
    }
    db.execute_one(&format!(
        "prepare p as select (1,2) in (select i,2 from {csv}) from (values(1)) o(i)"
    ))
    .unwrap();
}

#[test]
fn nested_row_correlation_cannot_replace_a_prepared_statement() {
    let mut db = Session::default();
    db.execute_one("prepare p as select 42").unwrap();
    for sql in [
        "select (select (1,2) = any(select t.i,2) from (values(1)) t(i))",
        "select exists(select (1,2) in (select t.i,2) from (values(1)) t(i))",
    ] {
        assert_eq!(
            db.execute_one(&format!("prepare p as {sql}")).unwrap_err(),
            "Not implemented Error: Correlated IN/ANY/ALL with multiple columns not yet supported"
        );
        assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(42)]]);
    }
    db.execute_one("prepare p as select (select (1,2) = any(select 1,2))")
        .unwrap();
    assert_eq!(
        db.execute_one("execute p").unwrap().rows,
        [vec![Bool(true)]]
    );
}

#[test]
fn unsupported_tuple_cannot_replace_a_prepared_statement() {
    let mut db = Session::default();
    db.execute_one("prepare p as select 42").unwrap();
    for sql in [
        "prepare p as select (1,2) = any(select row(1,2))",
        "prepare p as select (1,2) in (select s from (values ((1,2))) t(s))",
    ] {
        assert_eq!(db.execute_one(sql).unwrap_err(), "unsupported row value");
        assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(42)]]);
    }
}

#[test]
fn prepare_row_inputs_respects_local_names_and_defers_parameters() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int, j int); insert into t values (1,2);
        prepare p as select (i,j) = any(select i,j from t where i=$1),
            (i,j) in (select a.i,a.j from (values (1,2)) a(i,j)),
            (i,j) > all(select i,j from (select 0 as i, 3 as j) s)
        from t a",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("execute p(1)").unwrap().rows,
        [vec![Bool(true); 3]]
    );
}

#[test]
fn mutation_subqueries_see_the_statement_snapshot() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int);
         begin;
         insert into t values (1), (2), (3), (null);
         update t set i=i+10 where i in (select i+1 from t);
         delete from t where i not in (select i from t where i < 13);
         commit;",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by i nulls last")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(12)], vec![Null]]
    );
}

#[test]
fn nested_membership_respects_depth_limits() {
    let sql = format!("select {}1{}", "1 in (select ".repeat(26), ")".repeat(26));
    assert!(Session::default().execute_one(&sql).is_err());
}

#[test]
fn negation_preserves_unknown_and_filters_can_stop_at_a_match() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select not i in (1, null), not (i not in (1,2))
         from (values (1), (2)) t(i) where i in ('1', '2', 'invalid')",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Bool(false), Bool(true)], vec![Null, Bool(true)]]
    );
    assert!(
        db.execute_one("select 3 where 3 in ('1','invalid')")
            .is_err()
    );
}

#[test]
fn list_elements_are_coerced_before_comparing_with_the_probe() {
    let out = Session::default()
        .execute_one(
            "select 1.4::double in [2, '1.4'], 1::double in ['1.4', 2], 1.4::double in (2, '1.4')",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(false), Bool(true), Bool(true)]]);
}

#[test]
fn empty_lists_never_match_even_null() {
    let out = Session::default()
        .execute_one("select i in [], i not in [] from (values (null)) t(i) where i not in []")
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(false), Bool(true)]]);
}

#[test]
fn boolean_and_integer_values_share_a_membership_key() {
    let out = Session::default().execute_one(
        "select 1 in (values (true), (2)), 0 not in (values (2), (false)), 3 in (values (false), (2), (null))"
    ).unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(false), Null]]);
}

#[test]
fn typed_nulls_participate_in_values_comparison_types() {
    let out = Session::default()
        .execute_one(
            "select '1.4' in (values (true), (1), (null::double)),
                '1.4' not in (values (false), (1), (null::float)),
                1 in (values (true), (2), (null::double))",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Null, Null, Bool(true)]]);
}

#[test]
fn inserts_cast_values_directly_to_the_destination() {
    let mut db = Session::default();
    db.execute_one("create table dest(s varchar, b boolean)")
        .unwrap();
    db.execute_one("insert into dest values (true, true), (2, null::double)")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from dest").unwrap().rows,
        [
            vec![Text("true".into()), Bool(true)],
            vec![Text("2".into()), Null]
        ]
    );
}

#[test]
fn union_branches_share_a_membership_type() {
    let out = Session::default().execute_one("select 1 in (select true union all select 2), 0 not in (select 2 union all select false)").unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(false)]]);
}

#[test]
fn mixed_membership_keeps_float_precision() {
    let out = Session::default().execute_one("select '0.1' in (values (true), (2), (0.1::float)), '0.1' not in (values (2), (false), (0.1::float))").unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(false)]]);
}

#[test]
fn mixed_inputs_are_coerced_before_sorting_and_projection() {
    let out = Session::default()
        .execute_one(
            "select 1 in (select i from (values (true), (2)) t(i)),
                2 not in (values (2), (true) order by 1 limit 1),
                1 in (select true union all select 2 order by 1 desc limit 1)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(true), Bool(false)]]);
}

#[test]
fn empty_tuples_and_wide_integer_keys() {
    let out = Session::default()
        .execute_one(
            "select 1 in (), 1 not in (), 9007199254740993 in (select 9007199254740992),
          9007199254740993 in (values (9007199254740993::hugeint)),
          1::bigint in (values (true), (2::bigint))",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Bool(false),
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(true)
        ]]
    );
}

#[test]
fn qualify_scopes_are_independent_across_membership() {
    let out = Session::default()
        .execute_one(
            "select row_number() over(order by i) as rn from range(3) t(i)
         qualify rn in (select j from range(3) u(j) qualify row_number() over(order by j)=2)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1)]]);
}

#[test]
fn union_text_columns_are_resolved_before_membership_projection() {
    let out = Session::default()
        .execute_one(
            "select 1 in (select i from (select 1 as i, 'x' as v union all select 2, 3) t),
                '3' in (select 'x' union all select 3),
                'true' in (select 'x' union all select true)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true); 3]]);
}

#[test]
fn from_first_membership_queries() {
    let out = Session::default()
        .execute_one(
            "select 1 in (from range(3)), 1 not in (from range(3) t(i) select i where i > 1)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(true)]]);
}

#[test]
fn null_in_empty_tuple_differs_from_empty_list() {
    let out = Session::default()
        .execute_one("select null in (), null not in (), null in [], null not in []")
        .unwrap();
    assert_eq!(out.rows, [vec![Null, Null, Bool(false), Bool(true)]]);
}

#[test]
fn values_string_literals_adopt_an_established_input_type() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select 2 in (values (1), ('2')), 2 in (values (null), (1), ('2.4')),
                2 in (values (1), ('2.5'), (2.5::double)),
                '2' in (values (1), ('02') union all select '3'),
                true in (values (false), ('yes'))",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(true)
        ]]
    );
    for sql in [
        "select 2 in (values ('2'), (1))",
        "select 2 in (values (1), ('2'::varchar))",
        "select 1 in (values (1), ('bad'))",
        "select 1 in (values (1), ('bad') limit 1)",
        "select 'x' in (values (1), ('bad') union all select 'x')",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn grouped_membership_queries_keep_branch_and_outer_limits_separate() {
    let out = Session::default()
        .execute_one(
            "select 2 in ((select 1) union all select 2),
            2 not in ((select 1) union all (select 2) order by 1 limit 1),
            2 in (((values (1), (2) order by 1 desc limit 1)) union all select 3),
            1 in ((select 1 where false)), null in ((select 1 limit 0)),
            2 in ((1), (2)), 2 in (((1 + 1))), 2 not in ((3), (null))",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Bool(true),
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(false),
            Bool(true),
            Bool(true),
            Null
        ]]
    );
}

#[test]
fn grouped_queries_obey_depth_limit() {
    let sql = format!("select 1 in ({}select 1{})", "(".repeat(26), ")".repeat(26));
    assert!(Session::default().execute_one(&sql).is_err());
}

#[test]
fn grouped_order_can_reference_later_branch_aliases() {
    let out = Session::default().execute_one(
        "select 2 in ((select 1 as a union all select 2 as b) order by b desc limit 1),
                2 in (((select 1 as a union all select 2 as b)) union all select 3 as c order by b desc limit 2)").unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(true)]]);
}

#[test]
fn boolean_membership_does_not_trim_string_literals() {
    for sql in [
        "select true in (values (false), (' yes '))",
        "select true in (' yes ')",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn boolean_float_membership_requires_explicit_cast_for_typed_inputs() {
    let mut db = Session::default();
    for sql in [
        "select true in (select 1::double)",
        "select true in (select 1::float)",
        "select 1::double in (select true)",
        "select 1::float in (select true)",
        "select null::boolean in (select null::float where false)",
        "select true in [1::float]",
        "select 1::float in [true]",
        "select true in [true, 1::double]",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    let out = db
        .execute_one(
            "select true in (1::float), 1::double in (true), true in (select 1),
                1::double in (select true union all select 1::double)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true); 4]]);
}

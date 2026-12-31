use pointer::{Session, Value::*};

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
        "select i in (select t.missing) from range(2) t(i)",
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

#[test]
fn correlated_membership_binds_innermost_names_first() {
    let result = Session::default()
        .execute_one(
            "select i in (select t.i),
                i in (select x from (select 1 as x where t.i=1) d),
                i not in (select * from (select i from (values (1), (null)) u(i)
                    where t.i is not null) d),
                i in (select t.i from (values (2)) t(j) where j=i)
         from (values (1),(2),(null)) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Bool(true), Bool(true), Bool(false), Bool(false)],
            vec![Bool(true), Bool(false), Null, Bool(true)],
            vec![Null, Bool(false), Bool(true), Bool(false)],
        ]
    );
}

#[test]
fn correlated_membership_preserves_outer_join_rows_on_either_side() {
    let derived = "(select a.* from integers a where a.i=integers.i) d(x)";
    let series = "generate_series(1,2,1) s(y)";
    let mut db = Session::default();
    db.execute("create table integers(i integer); insert into integers values (1),(2),(3),(null);")
        .unwrap();
    for (left, join, right, third, last) in [
        (derived, "join", series, Bool(false), Bool(false)),
        (derived, "left join", series, Bool(true), Bool(false)),
        (derived, "right join", series, Null, Null),
        (series, "left join", derived, Null, Null),
        (series, "right join", derived, Bool(true), Bool(false)),
    ] {
        let sql = format!(
            "select i, i in (select d.x from {left} {join} {right} on d.x=s.y)
             from integers order by i nulls last"
        );
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            [
                vec![Int(1), Bool(true)],
                vec![Int(2), Bool(true)],
                vec![Int(3), third],
                vec![Null, last],
            ],
            "{sql}"
        );
    }
}

#[test]
fn correlated_membership_checks_width_types_and_outer_dependencies_before_execution() {
    for sql in [
        "select i in (select t.i,1) from range(0) t(i)",
        "select i in (select '1'::varchar where t.i=1) from range(0) t(i)",
        "select i in (select x from (select t.j as x) d) from (values (1,2)) t(i,j) group by i",
        "select i in (select i from (values (1)) a(i),(values (2)) b(i)) from range(1) t(i)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn mixed_case_derived_alias_shadows_outer_column() {
    let result = Session::default()
        .execute_one(
            "select i in (select x from (select 2 as X where t.i=1) d)
         from (values (1,1)) t(i,x)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(false)]]);
}

#[test]
fn derived_membership_promotes_wide_doubles_before_parent_casts() {
    let result = Session::default()
        .execute_one(
            "select 9007199254740993 in (select x::bigint from
             (select t.i + 9007199254740992 as x) d)
         from (values (1),(2::double)) t(i)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(false)], vec![Bool(false)]]);
}

#[test]
fn grouping_parentheses_preserve_correlated_membership_scope() {
    let result = Session::default()
        .execute_one(
            "select i in ((select t.i)), i in (select x from ((select t.i as x)) d)
         from (values (1)) t(i)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true), Bool(true)]]);
}

#[test]
fn unused_membership_still_checks_inner_predicates() {
    let mut db = Session::default();
    let result = db
        .execute_one("select exists(select 1 in (select cast('bad' as int)))")
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true)]]);
    assert!(
        db.execute_one("select exists(select 1 in (select 1 where cast('bad' as int)=1))")
            .is_err()
    );
}

#[test]
fn empty_correlated_membership_binds_without_running_dead_inputs() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select i in (select t.i from (select 'bad'::int) d where false),
                i not in (select x from (select t.i as x where 'bad'::int=1 limit 0) d)
         from (values (1),(null)) t(i)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Bool(false), Bool(true)], vec![Bool(false), Bool(true)]]
    );
    for (rhs, message) in [
        (
            "select t.i where false limit -1",
            "expected nonnegative row count",
        ),
        (
            "select t.i from range(1::double) limit 0",
            "expected integer range bound",
        ),
        (
            "select x from (select t.missing as x limit 0) d",
            "unknown column missing",
        ),
        (
            "select t.i, 1 where false",
            "IN query must return one column",
        ),
    ] {
        let sql = format!("select i in ({rhs}) from range(1) t(i)");
        assert_eq!(db.execute_one(&sql).unwrap_err(), message, "{sql}");
    }
}

#[test]
fn empty_membership_binds_but_does_not_evaluate_qualify_aliases() {
    let mut db = Session::default();
    let sql = |rhs: &str| {
        format!(
            "select cast(s as int) j, row_number() over(order by i) r
         from (values (1,'1'), (2,'bad')) t(i,s)
         qualify exists(select 1 where 1 in ({rhs}))"
        )
    };
    for rhs in ["select j limit 0", "select 1 where j=1 limit 0"] {
        assert!(db.execute_one(&sql(rhs)).unwrap().rows.is_empty());
    }
    assert_eq!(
        db.execute_one(&sql("select j")).unwrap_err(),
        "invalid numeric cast"
    );
    assert_eq!(
        db.execute_one(&sql("select r limit 0")).unwrap_err(),
        "correlated columns in window functions not supported"
    );
}

#[test]
fn membership_resolves_coalesce_fallbacks_after_binding_columns() {
    let mut db = Session::default();
    for sql in [
        "select 1 in (select coalesce(1,(select 2147483647+1),i) from (values(1)) v(i))",
        "select 1 in (select coalesce(1,(select 2147483647+1),v.i)) from (values(1)) v(i)",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [[Bool(true)]]);
    }
}

#[test]
fn grouped_cte_membership_keeps_outer_bindings() {
    let mut db = Session::default();
    for rhs in [
        "with a as (select 1 k) (select k from a where k=t.i)",
        "select k from (with a as (select 1 k) ((select k from a where k=t.i))) d",
    ] {
        let sql = format!("select i in ({rhs}) from range(2) t(i)");
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            [[Bool(false)], [Bool(true)]]
        );
    }
}

#[test]
fn unused_grouped_membership_skips_only_unreferenced_derived_projections() {
    let mut db = Session::default();
    let query = |item: &str| {
        format!(
            "select exists(select 1 in (with a as (select 1) (select {item} from (select 'bad'::int x) d)))"
        )
    };
    assert_eq!(db.execute_one(&query("1")).unwrap().rows, [[Bool(true)]]);
    assert_eq!(
        db.execute_one(&query("x")).unwrap_err(),
        "invalid numeric cast"
    );
}

#[test]
fn unused_membership_checks_filter_after_narrowing_integer_literals() {
    let mut db = Session::default();
    let sql = "select exists(select 1 in (select 1 from (select 1) d where 127::tinyint+1=128))";
    assert_eq!(db.execute_one(sql).unwrap_err(), "integer overflow");
    let valid = sql.replace("127::tinyint+1=128", "126::tinyint+1=127");
    assert_eq!(db.execute_one(&valid).unwrap().rows, [[Bool(true)]]);
}

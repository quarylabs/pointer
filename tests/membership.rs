use pointer::{Session, Value::*};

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
    assert!(db.execute_one("select 1 in (1, 'bad')").is_err());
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
        "select 1 in ()",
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
                '1.4' not in (values (null::float), (false), (1)),
                1 in (values (true), (null::double), (2))",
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
    let out = Session::default().execute_one("select '0.1' in (values (true), (2), (0.1::float)), '0.1' not in (values (0.1::float), (2), (false))").unwrap();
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

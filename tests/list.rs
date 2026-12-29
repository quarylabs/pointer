use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn constructors_have_a_shared_child_type_even_without_data() {
    assert_eq!(
        row("select typeof([]::bigint[][]), typeof([[],[1],null]),
        typeof(array[1::tinyint,2::smallint]), list_value(1, '2', null),
        [[1],[],null,[null]]::decimal(8,2)[][],
        ['hello world','a,b','NULL',null,'']::varchar"),
        [
            "BIGINT[][]",
            "INTEGER[][]",
            "SMALLINT[]",
            "[1, 2, NULL]",
            "[[1.00], [], NULL, [NULL]]",
            "[hello world, 'a,b', 'NULL', NULL, '']"
        ]
    );
    let out = Session::default()
        .execute_one("select [1, 2::bigint]")
        .unwrap();
    let Value::List(l) = &out.rows[0][0] else {
        panic!()
    };
    assert_eq!(l.as_slice(), &[Value::BigInt(1), Value::BigInt(2)]);
}

#[test]
fn overlap_and_containment_ignore_null_elements_not_null_lists() {
    use Value::{Bool, Null};
    let result = Session::default()
        .execute_one(
            "select list_has_any(a,b), list_has_all(a,b), a && b, a @> b, a <@ b
         from (values (1,[1,2],[2,3]), (2,[1,2],[2,2,null]), (3,[null],[null]),
                      (4,[],[1]), (5,[1],[]), (6,null,[]), (7,[null],null)) t(i,a,b)
         order by i",
        )
        .unwrap();
    const T: Value = Bool(true);
    const F: Value = Bool(false);
    assert_eq!(
        result.rows,
        vec![
            vec![T, F, T, F, F],
            vec![T, T, T, T, F],
            vec![F, T, F, T, T],
            vec![F, F, F, F, T],
            vec![F, T, F, T, F],
            vec![Null; 5],
            vec![Null; 5],
        ]
    );
}

#[test]
fn membership_uses_typed_keys_and_operator_precedence() {
    assert_eq!(
        row(
            "select true between [1] && [2] and true, true between false and [1] @> [1],
             true between [1] <@ [1] and true"
        ),
        ["true", "true", "true"]
    );
    assert_eq!(
        row("select array_has_any([[1,null]], [[1::bigint,null]]),
             array_has_all([[1,2]], [[2,1]]), ['A'] && ['a'],
             [9007199254740993] && [9007199254740992], [1.20] @> [1.2],
             [true,false] @> [0,1], [16777216::float] && [16777217],
             ['NaN'::double] && ['NaN'::double], [-0.0::double] && [0.0::double]"),
        [
            "true", "false", "false", "false", "true", "true", "true", "true", "true"
        ]
    );
    assert_eq!(
        row(
            "select typeof(null && null), true = [1] && [1], null @> [1] is null,
             [1] || [2] @> [2], not [1] && [1] or [2] @> [1]"
        ),
        ["BOOLEAN", "true", "true", "true", "false"]
    );
}

#[test]
fn membership_rejects_wrong_arity_and_incompatible_inputs_at_bind_time() {
    for expr in [
        "list_has_any([1])",
        "list_has_all([1],[1],[1])",
        "array_has_any([1],1)",
        "[1] && ['1']",
        "[[1]] @> [1]",
        "[true] <@ [1::double]",
    ] {
        assert!(
            Session::default()
                .execute_one(&format!("select {expr} from range(0)"))
                .is_err(),
            "{expr}"
        );
    }
}

#[test]
fn large_lists_can_be_disjoint_or_partially_contained() {
    assert_eq!(
        row("select a @> [], a && [null], a @> [null] from (select range(100000) a) t"),
        ["true", "false", "true"]
    );
    assert_eq!(
        row(
            "select list_has_any(a,b), list_has_all(a,b), a && range(3000,6000),
             a @> range(2000,3000), a <@ range(3001)
             from (select range(3000) a, range(2999,3001) b) t"
        ),
        ["true", "false", "false", "true", "true"]
    );
}

#[test]
fn nullable_nested_table_and_atomic_casts() {
    let mut s = Session::default();
    s.execute(
        "create table t(id int, x tinyint[][]);
        insert into t values (1,[[1,2],null]), (2,[]), (3,null)",
    )
    .unwrap();
    assert!(
        s.execute_one("insert into t values (4,[[3]]), (5,[[256]])")
            .is_err()
    );
    s.execute_one("update t set x=[[4,null]] where id=2")
        .unwrap();
    assert_eq!(
        s.execute_one("select id,x[1][-1],length(x) from t order by id")
            .unwrap()
            .rows,
        vec![
            vec![Value::Int(1), Value::TinyInt(2), Value::BigInt(2)],
            vec![Value::Int(2), Value::Null, Value::BigInt(1)],
            vec![Value::Int(3), Value::Null, Value::Null]
        ]
    );
}

#[test]
fn inclusive_slices_and_one_based_indexes() {
    assert_eq!(
        row("select a[0],a[-1],a[6],a[-4:-2],a[2:],a[:2],a[:-:-2],
        list_slice(a, 4, 1, -2),a[1:0], a[null],a[1:null],
        a[-9223372036854775808:9223372036854775807],
        a[5:1:-9223372036854775808] from (select [1,2,3,4,5] a) t"),
        [
            "NULL",
            "5",
            "NULL",
            "[2, 3, 4]",
            "[2, 3, 4, 5]",
            "[1, 2]",
            "[5, 3, 1]",
            "[4, 2]",
            "[]",
            "NULL",
            "NULL",
            "[1, 2, 3, 4, 5]",
            "[5]"
        ]
    );
}

#[test]
fn null_lists_and_null_members_are_distinct() {
    assert_eq!(
        row("select list_contains([1,null],2),contains([1,null],null),
        list_contains([],null), list_position([1,null],null),array_position([1],2),
        list_has([[1,null]], [1,null]),list_concat(null,[1],[],[2]),
        [1]||null, list_append(null,3),list_prepend(null,[1]),
        flatten([[1],null,[2,null]]), list_reverse([1,2])+[3],array_length([1],1)"),
        [
            "false",
            "NULL",
            "false",
            "2",
            "NULL",
            "true",
            "[1, 2]",
            "NULL",
            "[3]",
            "[NULL, 1]",
            "[1, 2, NULL]",
            "[2, 1, 3]",
            "1"
        ]
    );
}

#[test]
fn comparison_grouping_and_reduction() {
    assert_eq!(
        row(
            "select [1,null] = [1,null], [1,null]>[1,2], []<[1], null=[null],
        case when true then [1] else [2::bigint] end"
        ),
        ["true", "true", "true", "NULL", "[1]"]
    );
    assert_eq!(
        row("select count(distinct a),min(a),max(a),array_agg(a)
        from (values ([2]),([1,null]),([2]),(null),([])) t(a)"),
        ["3", "[]", "[2]", "[[2], [1, NULL], [2], NULL, []]"]
    );
    assert_eq!(
        row("select a,list(i) from (values ([1,null],1),([1,null],2)) t(a,i) group by a"),
        ["[1, NULL]", "[1, 2]"]
    );
    assert_eq!(row("select list(i) from range(0) t(i)"), ["NULL"]);
}

#[test]
fn invalid_operations_do_not_succeed_on_empty_inputs() {
    for sql in [
        "select [1,[2]]",
        "select list_extract(5,1) from range(0)",
        "select [1]['bad'] from range(0)",
        "select [1]||2",
        "select list_append([])",
        "select [1][1:2:0]",
        "select [1]::int[1]",
        "select flatten([1])",
        "values ([]),([1]),(['text']) order by 1",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn casts_preserve_child_boundaries_and_direct_insert_precision() {
    assert_eq!(
        row("select try_cast([['1','bad'],null,['2']] as int[][]),
        array_push_front([1,2],0),list_element([1,2],-1)"),
        ["[[1, NULL], NULL, [2]]", "[0, 1, 2]", "2"]
    );
    let mut s = Session::default();
    s.execute(
        "create table x(a hugeint[]); insert into x values ([9007199254740993]),([2::double])",
    )
    .unwrap();
    assert_eq!(
        s.execute_one("select a[1] from x order by 1 desc limit 1")
            .unwrap()
            .rows,
        vec![vec![Value::HugeInt(9007199254740993)]]
    );
}

#[test]
fn ordering_direct_inserts_does_not_round_list_elements() {
    for key in ["1", "2"] {
        let mut s = Session::default();
        s.execute(&format!(
            "create table t(id int,a hugeint[]);
            insert into t values (2,[9007199254740993]),(1,[2::double]) order by {key}"
        ))
        .unwrap();
        assert_eq!(
            s.execute_one("select a[1] from t").unwrap().rows,
            vec![
                vec![Value::HugeInt(2)],
                vec![Value::HugeInt(9007199254740993)]
            ]
        );
    }
}

#[test]
fn conditional_list_comparison_promotes_dates_to_midnight() {
    assert_eq!(
        row(
            "select nullif([date '2001-01-01'],[timestamp '2001-01-01']),
    case [[timestamp '2001-01-01']] when [[date '2001-01-01']] then 1 end"
        ),
        ["NULL", "1"]
    );
}

#[test]
fn temporal_promotion_is_not_used_to_validate_mixed_sort_keys() {
    assert!(
        Session::default()
            .execute_one(
                "values (date 'epoch'), (date '300000-01-01'),
        (timestamp 'epoch'), (null::int) order by 1"
            )
            .is_err()
    );
}

#[test]
fn filtered_columns_share_stored_list_payloads() {
    let mut db = Session::default();
    db.execute("create table x(a int[]); insert into x values ([1,2])")
        .unwrap();
    let out = db
        .execute_one("select a,a from x where a is not null")
        .unwrap();
    let [Value::List(a), Value::List(b)] = &out.rows[0][..] else {
        panic!()
    };
    assert!(std::sync::Arc::ptr_eq(a, b));
}

#[test]
fn windows_reject_incompatible_lists_after_an_empty_key() {
    for clause in ["order by", "partition by"] {
        let sql =
            format!("select row_number() over ({clause} x) from (values ([]),([1]),(['a'])) a(x)");
        assert_eq!(
            Session::default().execute_one(&sql).unwrap_err(),
            "incompatible list sort types"
        );
    }
}

#[test]
fn nonfinite_variable_defaults_round_trip_as_sql() {
    for ty in ["float", "double"] {
        let mut db = Session::default();
        db.execute(&format!(
            "set variable v = ['NaN'::{ty}, 'Infinity'::{ty}, '-Infinity'::{ty}];
            set variable n = 'NaN'::{ty};
            create table t(x {ty}[] default getvariable('v'), y {ty} default getvariable('n'))"
        ))
        .unwrap();
        let schema = db.execute_one("describe t").unwrap().rows;
        let list = &schema[0][4];
        let scalar = &schema[1][4];
        let result = row(&format!("select {list}, {scalar}, typeof({scalar})"));
        assert_eq!(result, ["[NaN, inf, -inf]", "NaN", &ty.to_uppercase()]);
    }
}

#[test]
fn scalar_ranges_are_typed_lists_not_table_sources() {
    assert_eq!(
        row(
            "select range(3), generate_series(3), range('1', 4::uinteger),
             generate_series(4, 1, -2), range(5, 1, -2), generate_series(5, 1, -2),
             range(2, 2), generate_series(2, 2), range(2, 5, -1),
             range(1, 5, 0), generate_series(1, 1, 0), typeof(range(0)),
             typeof(generate_series(NULL)), range(NULL, 5), range(2, NULL),
             generate_series(1, 4, NULL), range(999, 10000, 1000)[-1]"
        ),
        [
            "[0, 1, 2]",
            "[0, 1, 2, 3]",
            "[1, 2, 3]",
            "[4, 2]",
            "[5, 3]",
            "[5, 3, 1]",
            "[]",
            "[2]",
            "[]",
            "[]",
            "[]",
            "BIGINT[]",
            "BIGINT[]",
            "NULL",
            "NULL",
            "NULL",
            "9999"
        ]
    );
    let out = Session::default()
        .execute_one("select range(i) from range(3) t(i) order by i")
        .unwrap();
    let Value::List(list) = &out.rows[2][0] else {
        panic!()
    };
    assert_eq!(list.as_slice(), &[Value::BigInt(0), Value::BigInt(1)]);
}

#[test]
fn scalar_ranges_handle_full_width_steps_and_enforce_limits() {
    assert_eq!(
        row(
            "select range(-9223372036854775808, 9223372036854775807, 9223372036854775807),
             generate_series(9223372036854775807, -9223372036854775808, -9223372036854775808),
             generate_series(9223372036854775807, 9223372036854775807),
             length(range(1000000))"
        ),
        [
            "[-9223372036854775808, -1, 9223372036854775806]",
            "[9223372036854775807, -1]",
            "[9223372036854775807]",
            "1000000"
        ]
    );
    let mut s = Session::default();
    for sql in [
        "select range()",
        "select generate_series(0,1,2,3)",
        "select range(true)",
        "select range(3.0)",
        "select range(3::hugeint)",
        "select range(3::ubigint)",
        "select range('3'::varchar)",
        "select range(1000001)",
        "select generate_series(1000000)",
        "select generate_series(-9223372036854775808, 9223372036854775807)",
        "select range(200000) from range(20)",
    ] {
        assert!(s.execute_one(sql).is_err(), "{sql}");
    }
}

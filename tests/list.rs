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
fn list_sort_resolves_null_placement_per_direction_and_statement() {
    let results = Session::default()
        .execute(
            "
        create table t(i integer);
        insert into t values (2),(null),(1);
        select list_sort(list(i)), list_reverse_sort(list(i)) from t;
        set default_null_order='nulls_first';
        select list_sort(list(i)), list_reverse_sort(list(i)) from t;
        set default_null_order='sqlite';
        select list_sort(list(i)), list_reverse_sort(list(i)) from t;
        set default_null_order='postgres';
        select list_sort(list(i)), list_reverse_sort(list(i)) from t;
    ",
        )
        .unwrap();
    let pairs: Vec<_> = results
        .iter()
        .flat_map(|out| &out.rows)
        .filter(|r| r.len() == 2)
        .map(|r| [r[0].to_string(), r[1].to_string()])
        .collect();
    assert_eq!(
        pairs,
        [
            ["[1, 2, NULL]", "[2, 1, NULL]"],
            ["[NULL, 1, 2]", "[NULL, 2, 1]"],
            ["[NULL, 1, 2]", "[2, 1, NULL]"],
            ["[1, 2, NULL]", "[NULL, 2, 1]"],
        ]
    );
}

#[test]
fn sort_completed_lists_without_reordering_the_input() {
    assert_eq!(
        row(
            "select list_sort(array_agg(distinct i),'DESC','NULLS LAST') as sorted,
        list_reverse_sort(list(i),'NULLS_FIRST'), list(i)
        from (values (1,2),(1,null),(1,2),(1,5)) t(g,i) group by g"
        ),
        ["[5, 2, NULL]", "[NULL, 5, 2, 2]", "[2, NULL, 2, 5]"]
    );
    assert_eq!(
        row("select list_sort(list(i)) from (values (1)) t(i) where false"),
        ["NULL"]
    );
    assert_eq!(
        row("select list_sort([[2],[1,null],[1,2],null]), list_sort([]),
        list_reverse_sort(NULL), list_sort([1,2],NULL), list_sort(['b','a'])"),
        [
            "[[1, 2], [1, NULL], [2], NULL]",
            "[]",
            "NULL",
            "NULL",
            "[a, b]"
        ]
    );
    for sql in [
        "select list_sort(1)",
        "select list_sort([1], 'bad')",
        "select list_reverse_sort(list(1), 'DESC')",
        "select list_sort(list(1), 'ASC', 'bad')",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn list_sort_in_execute_arguments_uses_each_statements_null_order() {
    let results = Session::default()
        .execute(
            "prepare q as select $1;
             set default_null_order='sqlite';
             execute q(list_sort([null,1]));
             set default_null_order='postgres';
             execute q(list_sort([null,1]));",
        )
        .unwrap();
    assert_eq!(results[2].rows[0][0].to_string(), "[NULL, 1]");
    assert_eq!(results[4].rows[0][0].to_string(), "[1, NULL]");
}

#[test]
fn array_sort_aliases_share_list_options_and_subscripts() {
    assert_eq!(
        row("select array_sort([2,1],'DESC','NULLS LAST')[1],
                    array_reverse_sort([1,null,2],'NULLS FIRST')"),
        ["2", "[NULL, 2, 1]"]
    );
    assert_eq!(
        row(
            "select array_sort(list(i)), array_reverse_sort(array_agg(i))
             from (values (1),(null),(2)) t(i)"
        ),
        ["[1, 2, NULL]", "[2, 1, NULL]"]
    );
}

#[test]
fn grades_preserve_ties_and_use_one_based_positions() {
    assert_eq!(
        row(
            "select list_grade_up([3,1,3,1,2,3]), list_grade_up([3,1,3,1,2,3],'DESC'),
                    grade_up(['b','a','b','a','c']), array_grade_up([true,false,true])"
        ),
        [
            "[2, 4, 5, 1, 3, 6]",
            "[1, 3, 6, 5, 2, 4]",
            "[2, 4, 1, 3, 5]",
            "[2, 1, 3]"
        ]
    );
    assert_eq!(
        row("select list_grade_up([[3],[2,null],[2,1],[2,null],null]),
                    list_grade_up([1.20,0.1,1.2]::decimal(8,2)[]),
                    list_grade_up([9007199254740993,9007199254740992,9007199254740993])"),
        ["[3, 2, 4, 1, 5]", "[2, 1, 3]", "[2, 1, 3]"]
    );
}

#[test]
fn grade_nulls_follow_session_direction_or_explicit_placement() {
    let out = Session::default()
        .execute(
            "set default_null_order='sqlite';
         select list_grade_up(x), list_grade_up(x,'desc'),
                list_grade_up(x,'asc','nulls last'), list_grade_up(x,'desc','nulls first')
         from (values ([2,null,2,1,null])) t(x);",
        )
        .unwrap();
    assert_eq!(
        out[1].rows[0]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        [
            "[2, 5, 4, 1, 3]",
            "[1, 3, 4, 2, 5]",
            "[4, 1, 3, 2, 5]",
            "[2, 5, 1, 3, 4]"
        ]
    );
}

#[test]
fn grades_return_bigint_lists_even_for_empty_or_null_input() {
    assert_eq!(
        row(
            "select typeof(list_grade_up(null)), typeof(list_grade_up(null::varchar[])),
                    typeof(list_grade_up([])), list_grade_up([]), list_grade_up([null,null]),
                    list_grade_up(NULL), list_grade_up([2,1],NULL)"
        ),
        [
            "BIGINT[]", "BIGINT[]", "BIGINT[]", "[]", "[1, 2]", "NULL", "NULL"
        ]
    );
    assert_eq!(
        row(
            "select typeof(g), g from (select list_grade_up(list(x)) as g
             from (values ('b'),('a'),('b')) t(x)) q"
        ),
        ["BIGINT[]", "[2, 1, 3]"]
    );
    assert_eq!(
        row(
            "select typeof(g), g from (select list_grade_up(array_agg(x)) as g
             from (values ('b')) t(x) where false) q"
        ),
        ["BIGINT[]", "NULL"]
    );
    for sql in [
        "select list_grade_up(1)",
        "select list_grade_up('abc')",
        "select list_grade_up([1], 'bad')",
        "select list_grade_up([1], 'ASC', 'bad')",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

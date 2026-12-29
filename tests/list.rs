use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn comprehension_maps_typed_lists_and_keeps_original_positions() {
    assert_eq!(
        row("select ['thisisalongprefix_'||x for x in ['a', 'b', 'c', 'z']]"),
        ["[thisisalongprefix_a, thisisalongprefix_b, thisisalongprefix_c, thisisalongprefix_z]"]
    );
    assert_eq!(
        row("select [i for x,i in [null,2,3,4] if x>1 and i<>3],
             [x::int for x in ['bad','2'] if x='2'], [x for x in [null,0,1] if x],
             typeof([i for x,i in []]), typeof([x for x in null::int[] if true]),
             [x for x in null], [x for x in []], [x for x in [null,1]]"),
        [
            "[2, 4]",
            "[2]",
            "[1]",
            "BIGINT[]",
            "INTEGER[]",
            "NULL",
            "[]",
            "[NULL, 1]"
        ]
    );
}

#[test]
fn comprehension_scopes_captures_and_nested_lists() {
    assert_eq!(
        row(r#"select [t.for], [t.for+x for x in [1]] from (values (1)) t("for")"#),
        ["[1]", "[2]"]
    );
    assert_eq!(
        row("select [[x+y for y in [1,2] if y<=x] for x in [1,2]],
             [x for x in [x*2 for x in [1,2,3]] if x>2],
             [x+t.x+i for x,i in xs if x>lo], [x+1 for x in [1,2]][2],
             [[1,2],[3,4]], ['for','if'] from (values (10,[1,2,3],1)) t(x,xs,lo)"),
        [
            "[[2], [3, 4]]",
            "[4, 6]",
            "[14, 16]",
            "3",
            "[[1, 2], [3, 4]]",
            "[for, if]"
        ]
    );
}

#[test]
fn filter_casts_predicates_to_boolean() {
    assert_eq!(
        row("select [x for x in [0,1,2,null] if x and x<2],
             list_filter([0,1,2,null],lambda x:x or x=0),
             [x for x in [0,1,2,null] if not x],
             [x for x in [0,1,2,null] if not (x or null)]"),
        ["[1]", "[0, 1, 2]", "[0]", "[]"]
    );
    assert_eq!(
        row("select [x for x in ['t','TRUE','Y','yes','1','0','f','N','NO','false','on','off'] if x],
             list_filter([1,2],lambda x:'true'), [x for x in [1] if 0.01]"),
        ["[t, TRUE, Y, yes, 1, on]", "[1, 2]", "[1]"]
    );
    for sql in [
        "select [x for x in [1] if '2']",
        "select [x for x in [1] if 1::bignum]",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn filter_uses_the_same_lambda_scope_and_keeps_input_elements() {
    assert_eq!(
        row(
            "select list_transform(list_filter([0,1,2,3,4,5],lambda x:x%2=0),lambda y:y*y),
             filter([null,3,2],lambda x,i:i<>2), array_filter([2,3],lambda x:x>2)"
        ),
        ["[0, 4, 16]", "[NULL, 2]", "[3]"]
    );
}

#[test]
fn comprehension_rejects_invalid_scope_and_syntax() {
    for sql in [
        "select [x for x,x in [1]]",
        "select [x for x,i,j in [1]]",
        "select [x for x in 1]",
        "select [missing for x in []]",
        "select [x for x in [] if missing]",
        "select [x for x in [x]]",
        "select [x for x in [1] if v>0] from (values(1,2)) t(k,v) group by k",
        "select array[x for x in [1]]",
        "select [1,x for x in [1]]",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn transform_preserves_positions_and_binds_result_types_without_rows() {
    assert_eq!(
        row("select list_apply([null,5,2],lambda x,i:coalesce(x,10)+i),
             typeof(array_apply([],lambda x,i:i)), array_transform([],lambda x:1),
             apply(null,lambda x:42), typeof(list_transform(null::int[],lambda x:'a')),
             typeof(list_apply(null,lambda x:42)), typeof(list_apply([],lambda x:x)),
             list_apply([1,2],lambda x:null)"),
        [
            "[11, 7, 5]",
            "BIGINT[]",
            "[]",
            "NULL",
            "VARCHAR[]",
            r#""NULL""#,
            r#""NULL"[]"#,
            "[NULL, NULL]"
        ]
    );
}

#[test]
fn transform_nests_with_other_lambdas() {
    assert_eq!(
        row(
            "select list_apply([[3,1],[],NULL,[2]],lambda xs:list_apply(xs,lambda x:[x,x+1])),
             list_apply([[2,3],[4]],lambda xs:reduce(xs,lambda a,b:a+b))"
        ),
        ["[[[3, 4], [1, 2]], [], NULL, [[2, 3]]]", "[5, 4]"]
    );
}

#[test]
fn transform_resets_indices_and_captures_per_filtered_row() {
    let out = Session::default()
        .execute_one(
            "select list_apply(xs,lambda x,i:x+t.x+i)
         from (values ([9],0),([1,null],10),([4],30)) t(xs,x) where x>0 order by x",
        )
        .unwrap();
    assert_eq!(
        out.rows
            .iter()
            .map(|r| r[0].to_string())
            .collect::<Vec<_>>(),
        ["[12, NULL]", "[35]"]
    );
}

#[test]
fn transform_checks_parameter_and_capture_scope_at_bind_time() {
    for sql in [
        "select list_apply([1],lambda x,x:x)",
        "select list_apply([1],lambda x,i,j:x)",
        "select list_apply([1],lambda x:x,0)",
        "select list_apply(1,lambda x:x)",
        "select list_apply([],lambda x:missing)",
        "select list_apply([1],lambda x:x+v) from (values(1,2)) t(k,v) group by k",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn reduce_does_not_hoist_windows_out_of_lambda_scope() {
    assert!(
        Session::default()
            .execute_one(
                "select x from (values(2),(1)) t(x) qualify
         reduce([1],lambda a,x:a+row_number() over(order by x),0)=1"
            )
            .is_err()
    );
}

#[test]
fn reduce_grouping_checks_captures_but_not_parameters() {
    assert_eq!(
        row("select k,reduce([1,2],lambda a,x:a+x+k,0)
                    from (values (1),(1)) t(k) group by k"),
        ["1", "5"]
    );
    assert!(
        Session::default()
            .execute_one(
                "select reduce([1],lambda a,x:a+x+v,0) from (values(1,2)) t(k,v) group by k"
            )
            .is_err()
    );
    assert_eq!(
        row("select -reduce([1,2],lambda a,x:a+x) from (values(1)) t(k)"),
        ["-3"]
    );
}

#[test]
fn reduce_widens_and_rebinds_the_accumulator() {
    assert_eq!(
        row("select typeof(reduce([1.5,2.5],lambda a,x:a+x,100)),
             array_reduce([1.5,2.5],lambda a,x:a+x,100),
             typeof(list_reduce([1,1000,3],lambda a,x:a+x,100)),
             typeof(reduce([1,1e308,3],lambda a,x:a+x,100)),
             typeof(reduce([1.5,2.5],lambda a,x:a+x)),
             reduce([2,2],lambda a,x:a/x,1),
             reduce([1,2],lambda a,x:case when typeof(a)='BIGINT'
                                         then a+x else 0::bigint end,0)"),
        [
            "DECIMAL(12,1)",
            "104.0",
            "INTEGER",
            "DOUBLE",
            "DECIMAL(3,1)",
            "0.25",
            "3"
        ]
    );
}

#[test]
fn reduce_keeps_captures_and_indices_local_to_each_row() {
    let out = Session::default()
        .execute_one(
            "select list_reduce(l,lambda a,x,i:a+x+t.x+i,seed)
         from (values ([9],0,1), ([1],10,100), ([],20,200), (null,25,250),
                      ([1,2],30,300), ([1,null],40,400)) t(l,x,seed)
         where x>0 order by seed",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Value::BigInt(112)],
            vec![Value::BigInt(200)],
            vec![Value::Null],
            vec![Value::BigInt(366)],
            vec![Value::Null],
        ]
    );
    assert_eq!(
        row("select reduce([1,2],lambda a,x,i:a+x+i),
             reduce(['x','y'],lambda a,x:a||label||x,''),
             reduce([1,2],lambda a,x:reduce([3,4],lambda b,y:b+y+x,a),0)
             from (values ('B')) t(label)"),
        ["5", "BxBy", "20"]
    );
}

#[test]
fn reduce_distinguishes_missing_and_null_seeds_and_checks_unused_bodies() {
    assert_eq!(
        row("select reduce([null,2],lambda a,x:coalesce(a,10)+x),
                    reduce([],lambda a,x:a+x,42),
                    reduce(null,lambda a,x:a+x,5),
                    reduce([1,2],lambda a,x:a+x,null)"),
        ["12", "42", "NULL", "NULL"]
    );
    for sql in [
        "select reduce([],lambda a,x:a+x)",
        "select reduce(1,lambda a,x:a+x)",
        "select reduce([1],lambda a,x:missing)",
        "select reduce([1],lambda a,A:a)",
        "select reduce([1],lambda a:a)",
        "select reduce([1],lambda a,x:a||x)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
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
fn arrow_mode_is_resolved_per_statement() {
    let mut db = Session::default();
    let arrow = "select list_apply([1],x->x+1)";
    assert!(
        db.execute_one(arrow)
            .unwrap_err()
            .contains("Deprecated lambda arrow")
    );
    let outputs = db
        .execute(
            "
        set lambda_syntax to 'Enable_Single_Arrow';
        select current_setting('LAMBDA_SYNTAX'), apply([1], x->-x);
        set session lambda_syntax=disable_single_arrow;
        select apply([1], lambda x:x+1), [x+1 for x in [1]];
        reset lambda_syntax;
        select current_setting('lambda_syntax')",
        )
        .unwrap();
    assert_eq!(outputs[1].rows[0][0].to_string(), "Enable_Single_Arrow");
    assert_eq!(outputs[1].rows[0][1].to_string(), "[-1]");
    assert_eq!(outputs[3].rows[0][0].to_string(), "[2]");
    assert_eq!(outputs[3].rows[0][1].to_string(), "[2]");
    assert_eq!(outputs[5].rows[0][0].to_string(), "DEFAULT");
    assert!(db.execute_one(arrow).is_err());
    db.execute_one("pragma lambda_syntax=enable_single_arrow")
        .unwrap();
    for invalid in ["NULL", "'WARN_SINGLE_ARROW'", "'enable'", "1"] {
        assert!(
            db.execute_one(&format!("set lambda_syntax={invalid}"))
                .is_err()
        );
        db.execute_one(arrow).unwrap();
    }
    db.execute_one("set lambda_syntax=default").unwrap();
    assert!(db.execute_one(arrow).is_err());
}

#[test]
fn explicit_disable_overrides_shared_arrow_mode() {
    let mut db = Session::default();
    let mut other = db.connect();
    let arrow = "select array_reduce([1,2],(a,b)->a+b)";
    db.execute_one("set lambda_syntax='DISABLE_SINGLE_ARROW'")
        .unwrap();
    other
        .execute_one("set global lambda_syntax='ENABLE_SINGLE_ARROW'")
        .unwrap();
    assert!(db.execute_one(arrow).is_err());
    other.execute_one(arrow).unwrap();
    db.execute_one("reset session lambda_syntax").unwrap();
    db.execute_one(arrow).unwrap();
    db.execute_one("set lambda_syntax='DEFAULT'").unwrap();
    assert!(db.execute_one(arrow).is_err());
    db.execute_one("reset global lambda_syntax").unwrap();
    assert!(other.execute_one(arrow).is_err());
}

#[test]
fn arrow_bodies_keep_full_precedence_and_lambda_scope() {
    let mut db = Session::default();
    db.execute_one("set lambda_syntax=enable_single_arrow")
        .unwrap();
    let out = db
        .execute_one(
            r#"select
        list_transform([1,2,3], x -> x+1 > 2),
        list_filter([1,2,3], x -> x>1 and x<3),
        array_apply([3,5], (x,i) -> x+i),
        reduce([3,5], (a,x,i) -> a+x+i, 0),
        apply([[1,2]], (xs -> apply(xs,lambda y:y+v))),
        filter([1,2], ("lambda")->"lambda"=1)
        from (values (3)) t(v)"#,
        )
        .unwrap();
    assert_eq!(
        out.rows[0]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        [
            "[false, true, true]",
            "[2]",
            "[4, 7]",
            "11",
            "[[4, 5]]",
            "[1]"
        ]
    );
    for sql in [
        "select 1->2",
        "select abs(x->x)",
        "select apply(x->x,lambda y:y)",
        "select apply([1],x->>1)",
        "select apply([1],x->x->1)",
        "select apply([1],x=>x)",
        "select apply([1],x - > x)",
        "select apply([1],(x+1)->x)",
        "select apply([1],t.x->x)",
        "select apply([1],null->42)",
        "select apply([1],(x,X)->x)",
        "select apply([1],x,i->x)",
        "select apply([1],lambda (x):x)",
        "select reduce([1],x->x)",
        "select reduce([1],(x,y)->x+y,z->z)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn prepared_arrows_check_mode_when_bound() {
    let mut db = Session::default();
    let fixed = "prepare p as select apply([1],x->x)";
    assert!(db.execute_one(fixed).is_err());
    db.execute_one("set lambda_syntax=enable_single_arrow")
        .unwrap();
    db.execute_one(fixed).unwrap();
    db.execute(
        "create table t(i int); insert into t values (1);
        prepare table_query as select apply([i],x->x+1) from t",
    )
    .unwrap();
    db.execute_one("prepare q as select apply([1],x->x+$1)")
        .unwrap();
    db.execute_one("reset lambda_syntax").unwrap();
    db.execute_one("execute p").unwrap();
    assert!(
        db.execute_one("execute table_query")
            .unwrap_err()
            .contains("Deprecated lambda arrow")
    );
    assert!(db.execute_one("execute q(1)").is_err());
}

#[test]
fn temporary_restart_retains_only_global_lambda_mode() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "set global lambda_syntax=enable_single_arrow;
                set session lambda_syntax=disable_single_arrow",
    )
    .unwrap();
    let mut reopened = db.restart().unwrap();
    reopened.execute_one("select apply([1], x->x)").unwrap();
    reopened.execute_one("reset global lambda_syntax").unwrap();
    assert!(reopened.execute_one("select apply([1], x->x)").is_err());
}

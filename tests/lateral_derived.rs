use pointer::Session;

fn check(sql: &str, expected: &[&str]) {
    let out = Session::default().execute_one(sql).unwrap();
    let rows: Vec<_> = out
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect();
    assert_eq!(rows, expected);
}

#[test]
fn values_bind_comma_prefix_and_join_input() {
    check(
        "select a.i,b.i,s.x from (values(1),(2)) a(i),
        (values(2),(3)) b(i) left join lateral (values(a.i),(a.i+b.i),(a.i)) s(x)
        on s.x=b.i order by all",
        &["1,2,NULL", "1,3,NULL", "2,2,2", "2,2,2", "2,3,NULL"],
    );
}

#[test]
fn projection_chains_and_nulls() {
    check(
        "select i,y,z from (values (1),(1),(null)) t(i),
        lateral (select t.i+1 as y) u, lateral (values(y*2),(i)) v(z)
        order by all nulls last",
        &[
            "1,2,1",
            "1,2,1",
            "1,2,4",
            "1,2,4",
            "NULL,NULL,NULL",
            "NULL,NULL,NULL",
        ],
    );
}

#[test]
fn local_chain_shadows_prefix_only_inside_join() {
    check(
        "select a.i,b.i,x from (values(1)) a(i), (values(2)) b(i)
         join lateral (select i+a.i as x) s on x=i+1",
        &["1,2,3"],
    );
    check(
        "select x from (values(9)) a(i), (values(1)) b(i)
         cross join lateral (values(i)) s(x)",
        &["1"],
    );
    assert_eq!(
        Session::default()
            .execute_one(
                "select i from (values(9)) a(i), (values(1)) b(i)
                 cross join lateral (values(i)) s(x)"
            )
            .unwrap_err(),
        "ambiguous column i"
    );
}

#[test]
fn filters_use_the_same_local_scope_and_reject_local_ambiguity() {
    check(
        "select x from (values(7)) a(i), (values(2)) b(i)
         left join lateral (select i as x where i=2
         qualify row_number() over ()=1 and i=2) s on i=x",
        &["2"],
    );
    assert_eq!(
        Session::default()
            .execute_one(
                "select x from (values(7)) a(i), (values(2)) b(i)
                 cross join (values(3)) c(i) cross join lateral (values(i)) s(x)"
            )
            .unwrap_err(),
        "ambiguous column i"
    );
}

#[test]
fn combines_with_lateral_series_in_both_directions() {
    check(
        "select i,x,y from (values(1),(2)) t(i), lateral range(i) r(x),
         lateral (values (x+i)) s(y) order by i,x",
        &["1,0,1", "2,0,2", "2,1,3"],
    );
    check(
        "select i,j from range(2) t(i), lateral (select i+1 as n) u,
         lateral range(n) r(j) order by i,j",
        &["0,0", "1,0", "1,1"],
    );
}

#[test]
fn qualify_runs_per_left_row() {
    check(
        "select * from (values (1),(2),(3)) t(i) left join lateral
        (select i*2 as y,row_number() over () as rn where i>1 qualify rn=1)
        u on y<6 order by i",
        &["1,NULL,NULL", "2,4,1", "3,NULL,NULL"],
    );
    check(
        "from (values(1),(2)) t(i), lateral (select i+1 qualify row_number() over ()=1) order by i",
        &["1,2", "2,3"],
    );
    check(
        "from (select 42) t(i), lateral (select i,row_number() over () qualify null)",
        &[],
    );
}

#[test]
fn schema_checks_do_not_depend_on_left_cardinality() {
    check(
        "select count(*) from range(0) t(i), lateral (values(i),(i+1)) u(x)",
        &["0"],
    );
    for sql in [
        "from range(0) t(i), lateral (values (missing))",
        "from range(0) t(i), lateral (select i) u(a,b)",
        "from range(0) t(i), lateral (values(i),(1,2))",
        "from range(0) t(i), lateral (select i qualify true)",
        "from range(0) t(i), lateral (select missing from range(1))",
        "from range(0) t(i) full join lateral (values(i)) u(x) on true",
        "from range(0) t(i), lateral (select i limit 1)",
        "from range(0) t(i), lateral (select j), range(1) s(j)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn product_budget_precedes_on_filter() {
    let values = vec!["(i)"; 1000].join(",");
    let sql = format!(
        "select count(*) from range(1001) t(i) join lateral (values {values}) r(x) on false"
    );
    let result = Session::default().execute_one(&sql);
    assert!(
        result
            .err()
            .unwrap()
            .to_string()
            .contains("cross product limit")
    );
}

#[test]
fn lateral_aliases_are_case_insensitive() {
    check(
        "select s.total, s.RN from range(1) t(i), lateral
         (select i as Total, row_number() over () as RN qualify rn=1) s",
        &["0,1"],
    );
}

#[test]
fn lateral_where_uses_numeric_truthiness() {
    check(
        "from (values (0),(1),(null)) t(i), lateral (select i where i) s",
        &["1,1"],
    );
}

#[test]
fn local_lateral_joins_defer_the_comma_product() {
    check(
        "select count(*) from range(1001) a(i), range(1000) b(i)
         cross join lateral (select row_number() over () as rn qualify rn=0) s",
        &["0"],
    );
    check(
        "select count(*) from range(1001) a(i), range(1000) b(i)
         cross join lateral (select i where false) s",
        &["0"],
    );
    check(
        "select count(*) from range(1001) a(i), range(1000) b(i)
         join lateral (values(i)) s(x) on x<>i",
        &["0"],
    );
    check(
        "select x from range(2) a(i), range(2) b(j)
         join lateral (values(j)) s(x) on x=a.i order by x",
        &["0", "1"],
    );
}

#[test]
fn qualify_prefers_an_outer_table_named_alias() {
    check(
        r#"select x from (values(2)) "alias"(rn), (values(4)) b(x)
           cross join lateral (select row_number() over () as rn qualify alias.rn=1) s"#,
        &[],
    );
}

#[test]
fn dependent_chains_preserve_prefix_rows_and_local_stars() {
    for chain in [
        "(values(2)) b(k) left join (values(3)) c(l) on i+k=l",
        "lateral (select * from (values(2)) b(k) left join (values(3)) c(l) on i+k=l) t(x)",
    ] {
        check(
            &format!(
                "select * from (values(1),(2),(2),(null)) a(i), {chain} order by all nulls last"
            ),
            &["1,2,3", "2,2,NULL", "2,2,NULL", "NULL,2,NULL"],
        );
    }
    check(
        "select a.i,t.x,t.l from (values(1),(2),(2),(null)) a(i)
        left join lateral (select k+a.i, l from (values(2)) b(k)
        join (values(3),(4)) c(l) on i+k=l where l=4) t(x)
        on true order by all nulls last",
        &["1,NULL,NULL", "2,4,4", "2,4,4", "NULL,NULL,NULL"],
    );
    check(
        "select count(*) from range(0) t(i), lateral (select i from range(1))",
        &["0"],
    );
}

#[test]
fn ordinary_join_uses_local_names_before_the_prefix() {
    check(
        "select a.i,b.i,c.j from (values(9)) a(i), (values(2)) b(i)
        join (values(11)) c(j) on i+a.i=j",
        &["9,2,11"],
    );
    check(
        "select count(*) from range(1001) a(i), range(1001) b(i)
        join (values(-1)) c(j) on i=j",
        &["0"],
    );
    for sql in [
        "select i from (values(9)) a(i), (values(2)) b(i) join (values(11)) c(j) on i+a.i=j",
        "from range(0) a(i), (values(2)) b(k) join (values(3)) c(l) on missing+k=l",
        "from (values(1)) a(i), lateral (select b.* from (values(2)) b(k)) t(x,y)",
        "select b.k from (values(1)) a(i), lateral (select * from (values(2)) b(k)) t(x)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn lateral_from_promotes_wide_double_results_before_comparison() {
    check(
        "select count(*) from range(1) a, lateral
        (select x+9007199254740992 as v from (values (1),(0e0)) b(x)) s
        where v=9007199254740992",
        &["2"],
    );
}

#[test]
fn lateral_projection_can_follow_independent_outer_join() {
    check(
        "select x,k,l from range(1) a(i), lateral
        (select i as x,k,l from (values(2)) b(k) full join (values(3)) c(l) on k=l) t
        order by all nulls last",
        &["0,2,NULL", "0,NULL,3"],
    );
}

#[test]
fn lateral_from_defers_unused_comma_product() {
    check(
        "select count(*) from range(1001) a(i), range(1000) b(i)
        cross join lateral (select i+k from range(1) c(k) where false) s",
        &["0"],
    );
    check(
        "select a.i,b.j,s.x from range(2) a(i), range(1) b(j)
        cross join lateral (select j as x from range(1) c(k) join range(1) d(l) on k+l=a.i) s",
        &["0,0,0"],
    );
}

#[test]
fn empty_lateral_input_binds_without_executing_inner_joins() {
    check(
        "select count(*) from range(0) a(i), lateral (select i as x
        from (values ('bad')) b(k) join range(1) c(l) on k::int=l) s",
        &["0"],
    );
    assert!(
        Session::default()
            .execute_one(
                "from range(0) a(i), lateral
        (select i as x from range(1) b(k) join range(1) c(l) on missing=l) s"
            )
            .is_err()
    );
}

#[test]
fn standalone_lateral_keeps_derived_projection_pruning() {
    check(
        "select row_number() over(order by i) r
         from lateral (select (select 'bad'::int) i) t qualify r=1",
        &["1"],
    );
    check(
        "select (select 'bad'::int) from lateral (select 1 as n) t where n=2",
        &[],
    );
}

#[test]
fn lateral_qualify_cannot_re_evaluate_a_volatile_alias() {
    let sql = "from range(1) t(i), lateral (select random()+i as v
               qualify row_number() over ()=1 and v>0) s";
    assert!(
        Session::default()
            .execute_one(sql)
            .unwrap_err()
            .contains("side effects")
    );
}

use pointer::{Session, Value::*};

#[test]
fn scalar_preserves_type_and_nulls() {
    let mut db = Session::default();
    db.execute(
        "create table t as select (select 'text' where false) as s;
                insert into t values ('other');",
    )
    .unwrap();
    let result = db
        .execute_one(
            "select s, (select null), (select s from t where s is not null)
         from t order by s nulls first",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Null, Null, Text("other".into())],
            vec![Text("other".into()), Null, Text("other".into())]
        ]
    );
}

#[test]
fn check_width_even_when_empty_and_cardinality_after_limit() {
    let mut db = Session::default();
    for sql in ["select (select 1, 2 where false)", "select (values (1, 2))"] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .to_string()
                .contains("must return one column")
        );
    }
    for sql in [
        "select (values (1), (1))",
        "select (select null union all select null)",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .to_string()
                .contains("More than one row returned")
        );
    }
    assert_eq!(
        db.execute_one("select 2 + (values (1), (3) order by 1 desc limit 1), (select 1 limit 0)")
            .unwrap()
            .rows,
        [vec![Int(5), Null]]
    );
}

#[test]
fn nested_inputs_bind_in_their_own_scope() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select i, (select min(i) from (values (0),(1)) u(i)) from (values (2),(3)) t(i)
        where i in (select (values (2))) group by i"
        )
        .unwrap()
        .rows,
        [vec![Int(2), Int(0)]]
    );
    assert!(
        db.execute_one("select (select t.i) from range(2) t(i)")
            .is_err()
    );
    let sql = format!("select {}1{}", "(select ".repeat(26), ")".repeat(26));
    assert!(db.execute_one(&sql).is_err());
}

#[test]
fn exists_checks_rows_not_width_or_nullness() {
    let result = Session::default()
        .execute_one(
            "select exists(select null, null), not exists(select 1 where false),
            exists(values (1), (2)), exists(select 1 limit 0)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Bool(true), Bool(true), Bool(true), Bool(false)]]
    );
}

#[test]
fn mutations_read_once_before_writing() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1), (2);
        update t set i=i+(select min(i) from t);",
    )
    .unwrap();
    assert!(db.execute_one("update t set i=(select i from t)").is_err());
    assert_eq!(
        db.execute_one("select i from t order by i").unwrap().rows,
        [vec![Int(2)], vec![Int(3)]]
    );
    db.execute_one("delete from t where i=(select min(i) from t)")
        .unwrap();
    assert_eq!(
        db.execute_one("select i from t").unwrap().rows,
        [vec![Int(3)]]
    );
}

#[test]
fn scalar_inputs_reuse_membership_coercions() {
    let result = Session::default()
        .execute_one(
            "select (select null) in [], (select 1.4) in [2, '1.4'],
                (values (true), (2) limit 1), (select 1) in (values (true), (2))",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Bool(false), Bool(false), Int(1), Bool(true)]]
    );
}

#[test]
fn mixed_scalar_and_exists_inputs_are_coerced_before_sorting() {
    let result = Session::default()
        .execute_one(
            "select (values (2), (true) order by 1 limit 1),
                exists(select true union all select 2 order by 1 desc limit 1)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(1), Bool(true)]]);
}

#[test]
fn skipped_create_binds_exists_without_evaluating_it() {
    let mut db = Session::default();
    db.execute("create table t(i int)").unwrap();
    db.execute_one(
        "create table if not exists t as select exists(select 1 where cast('bad' as int)=0)",
    )
    .unwrap();
    assert!(
        db.execute_one("create table if not exists t as select exists(select missing)",)
            .is_err()
    );
}

#[test]
fn parentheses_preserve_exists_correlation() {
    let rows = Session::default()
        .execute_one(
            "select i, exists(((select 1 where t.i=1))), not exists((select 1 where t.i=0)),
                    exists((select 1) limit 0)
             from range(2) t(i) order by i",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![BigInt(0), Bool(false), Bool(false), Bool(false)],
            vec![BigInt(1), Bool(true), Bool(true), Bool(false)],
        ]
    );
}

#[test]
fn exists_filters_unknown_comparisons() {
    let mut db = Session::default();
    db.execute("create table integers(i int); insert into integers values (1),(2),(3),(null);")
        .unwrap();
    let output = db
        .execute_one(
            "select i, exists(select i from integers where i1.i>2),
 exists(select i from integers where i=i1.i),
 not exists(select null from integers where i<i1.i)
 from integers i1 order by i nulls first",
        )
        .unwrap();
    assert_eq!(
        output.rows,
        [
            vec![Null, Bool(false), Bool(false), Bool(true)],
            vec![Int(1), Bool(false), Bool(true), Bool(true)],
            vec![Int(2), Bool(false), Bool(true), Bool(false)],
            vec![Int(3), Bool(true), Bool(true), Bool(false)],
        ]
    );
    assert_eq!(
        db.execute_one(
            "select i from integers i1 where not exists(select i from integers where i=i1.i)"
        )
        .unwrap()
        .rows,
        [vec![Null]]
    );
}

#[test]
fn derived_table_scope_does_not_hide_outer_table() {
    let mut db = Session::default();
    db.execute("create table t0(c2 int);insert into t0 values (null),(1);")
        .unwrap();
    assert_eq!(
        db.execute_one(
            "select t0.c2 from t0 where not exists (
 select 1 from (select t0.c2 as col0 from t0) as subquery
 where t0.c2=subquery.col0)"
        )
        .unwrap()
        .rows,
        [vec![Null]]
    );
}

#[test]
fn nested_scopes_shadow_columns_and_aliases_independently() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select exists(select 1 from (values (1)) a(i) where i=o.i),
                exists(select o.i where i=2),
                exists(select 1 from (values (1)) o(i) where o.i=1),
                exists(select 1 from (values (2)) a(j)
                       where exists(select 1 where j=o.i)),
                exists(select 1 where i=2 limit 0)
         from (values (1),(2)) o(i)",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![
                Bool(true),
                Bool(false),
                Bool(true),
                Bool(false),
                Bool(false)
            ],
            vec![Bool(false), Bool(true), Bool(true), Bool(true), Bool(false)],
        ]
    );
    for sql in [
        "select exists(select o.missing from range(1) o(j)) from range(1) o(i)",
        "select exists(select 1 from range(1) a(i), range(1) b(i) where i=o.i) from range(1) o(i)",
        "select exists(select 1 where missing=1) from range(0)",
        "select exists(select 1 where j=1) from (values (1,2)) o(i,j) group by i",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn correlated_exists_skips_projected_scalar_cardinality_checks() {
    let rows = Session::default()
        .execute_one(
            "select i, exists(select (select 1 union all select 2) where i=1)
             from range(2) t(i) order by i",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [vec![BigInt(0), Bool(false)], vec![BigInt(1), Bool(true)]]
    );
}

#[test]
fn qualified_exists_falls_back_by_column_not_just_alias() {
    let rows = Session::default()
        .execute_one(
            "select x, exists(select t.x from (values (1)) t(y) where t.x=1),
                    exists(select 1 from (values (1)) t(x) where t.x=1),
                    not exists(select 1 from (values (1)) t(y)
                               where exists(select 1 where t.x=t.y))
             from (values (1),(2)) t(x) order by x",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Int(1), Bool(true), Bool(true), Bool(false)],
            vec![Int(2), Bool(false), Bool(true), Bool(true)],
        ]
    );
}

#[test]
fn qualified_star_preserves_exists_correlation_and_source_checks() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select i, exists(select r.* from range(1) r(j) where r.j=t.i)
         from range(2) t(i) order by i",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [vec![BigInt(0), Bool(true)], vec![BigInt(1), Bool(false)]]
    );
    for sql in [
        "select exists(select missing.* from range(1) r(j))",
        "select exists(select r.* from range(1) r(i), range(1) r(j))",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn correlated_predicates_use_the_statement_snapshot() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1),(2),(3);
        delete from t where exists(select 1 from t prev where prev.i=t.i-1);",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(1)]]
    );
}

#[test]
fn exists_in_join_sees_each_candidate_before_null_padding() {
    let rows = Session::default()
        .execute_one(
            "select l.a, r.b from (values (1), (2)) l(a)
         full outer join (values (10), (20)) r(b)
           on exists (select 1 where l.a = 1 and r.b = 10)
         where exists (select 1 where l.a + r.b = 11)
         order by all",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(1), Int(10)]]);
}

#[test]
fn exists_preserves_outer_duplicates_but_not_inner_multiplicity() {
    let rows = Session::default()
        .execute_one(
            "select k, count(*) from (values (1,10),(1,11),(2,20),(null,40)) l(k,v)
         where exists (select 1 from (values (1,1),(1,1),(1,2),(2,5),(null,7)) r(k,c)
                       where r.k=l.k and r.c>l.v-10)
         group by k order by all",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(1), BigInt(2)]]);
}

#[test]
fn exists_keeps_window_and_source_slots_separate() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select i from range(3) t(i)
             qualify row_number() over(order by i)>0 and exists(select 1 where t.i=1)",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![BigInt(1)]]);
    let rows = db
        .execute_one(
            "select exists(select 1 from range(2) offset 2),
                    exists(select 1 from range(2) t(i) qualify row_number() over(order by i)>2)",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Bool(false), Bool(false)]]);
}

#[test]
fn from_first_scalar_keeps_qualify_windows_local() {
    let result = Session::default()
        .execute_one(
            "select row_number() over(order by i) as rn from range(3) t(i)
             qualify rn = (from range(3) u(j) select j qualify row_number() over(order by j)=2)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(1)]]);
}

#[test]
fn exists_coerces_trailing_string_literals_but_not_varchar_columns() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select exists(values (1), ('2'))")
            .unwrap()
            .rows,
        [vec![Bool(true)]]
    );
    for sql in [
        "select exists(values ('2'), (1))",
        "select exists(values (1), ('bad'))",
        "select exists(values (1), ('2'::varchar))",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn scalar_union_with_parenthesized_first_branch() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select ((select 1) union all select 2 order by 1 limit 1),
                    ((values (1)) union all select 2 order by 1 desc limit 1),
                    exists((select 1 where false) union all select 2),
                    ((select 1) + 2), ((select 4))",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Int(1), Int(2), Bool(true), Int(3), Int(4)]]
    );
    assert!(
        db.execute_one("select ((select 1) union all select 2)")
            .unwrap_err()
            .contains("More than one row returned")
    );
}

#[test]
fn scalar_first_list_item_is_not_a_grouped_query() {
    let result = Session::default()
        .execute_one("select 2 in ((select 1), 2), 3 in (((select 1) + 2), 4)")
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true), Bool(true)]]);
}

#[test]
fn scalar_execution_waits_for_the_selected_branch() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select case when false then (select 1 union all select 2) else 1 end,
                if(false, (select cast('bad' as int)), 2),
                if(1=1, 3, (select 1 union all select 2)),
                case 1 when 1 then 4 else (select (select 1 union all select 2)) end",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(1), Int(2), Int(3), Int(4)]]);
    assert!(
        db.execute_one(
            "select case when i=1 then (select 1 union all select 2) else 1 end from range(2) t(i)"
        )
        .unwrap_err()
        .contains("More than one row returned")
    );
    for sql in [
        "select if(false, (select missing), 1)",
        "select coalesce(3, (select 1 union all select 2))",
        "select if(false, (select 1 where cast('bad' as int)>0), 1)",
        "select case when false then (select 1, 2) else 1 end",
        "select coalesce(1, (select i from missing))",
        "select exists(select missing)",
        "select exists(select (select 1,2))",
        "select exists(select 1 where missing)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn exists_skips_only_unused_projections() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select exists(select cast('bad' as int)),
                exists(select cast('bad' as int) where false),
                exists(select sum(cast('bad' as int))),
                exists(select (select 1 union all select 2)),
                exists(select 1, cast('bad' as int) order by 1),
                exists(select cast('bad' as int) from range(2) offset 1),
                exists(select cast('bad' as int) from range(2) qualify row_number() over()=1)",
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
            Bool(true),
            Bool(true)
        ]]
    );
    for sql in [
        "select exists(select 1 where cast('bad' as int)=0)",
        "select exists(select cast('bad' as int) order by 1)",
        "select exists(select distinct cast('bad' as int))",
        "select exists(select cast('bad' as int) as n from range(2) qualify row_number() over()=1 and n=1)",
        "select exists(select 1 where (select 1 union all select 2)=1)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn update_skips_unused_scalar_projections_but_binds_them() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); insert into t values (1),(2);
         update t set x=if(false,(select cast('bad' as int) from range(2)),(select x+1))
         where exists(select (select 1 from range(2)) where x=2);",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select x from t order by x").unwrap().rows,
        [vec![Int(1)], vec![Int(3)]]
    );
    assert!(
        db.execute_one("update t set x=if(false,(select missing),x)")
            .is_err()
    );
    assert!(
        db.execute_one("update t set x=if(false,(select x where cast('bad' as int)=1),2)")
            .is_err()
    );
    db.execute_one(
        "update t set x=if(false,
            (select (select 1 where cast(s as int)=1) from (values ('bad')) a(s)),2)",
    )
    .unwrap();
    for limit in [0, 1] {
        let sql = format!(
            "update t set x=if(false,(select x from (values ('1'),('bad')) v(k)
             where cast(k as int)>0 limit {limit}),2)"
        );
        assert_eq!(db.execute_one(&sql).is_ok(), limit == 0);
    }
}

#[test]
fn update_scalars_see_the_original_target_in_set_and_where() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int, y int);
         insert into t values (1,10),(2,20),(3,30);
         update t set x=(select x);
         update t set x=(select y), y=(select (select t.x + 1))
         where (select x < 3);",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by x").unwrap().rows,
        [
            vec![Int(3), Int(30)],
            vec![Int(10), Int(2)],
            vec![Int(20), Int(3)]
        ]
    );
}

#[test]
fn update_scalar_lookup_shadows_bare_names_and_reads_a_snapshot() {
    let mut db = Session::default();
    db.execute(
        "create table t(k int, x int);
         insert into t values (1,10),(2,20),(3,30);
         update t set x=(select x from t prev where k=t.k-1);",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select k, x from t order by k")
            .unwrap()
            .rows,
        [
            vec![Int(1), Null],
            vec![Int(2), Int(10)],
            vec![Int(3), Int(20)]
        ]
    );
    db.execute_one("update t set x=((select t.x+1 from (values (1)) t(y) limit (1+0)))")
        .unwrap();
    assert_eq!(
        db.execute_one("select x from t order by x nulls first")
            .unwrap()
            .rows,
        [vec![Null], vec![Int(11)], vec![Int(21)]]
    );
    for sql in [
        "update t set x=(select missing) where false",
        "update t set x=(select x, k)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn update_scalar_checks_cardinality_per_row_before_publishing() {
    let mut db = Session::default();
    db.execute("create table t(x int); insert into t values (1),(2)")
        .unwrap();
    let error = db
        .execute_one("update t set x=(select null from (values (1),(2)) s(k) where k<=x)")
        .unwrap_err();
    assert!(error.to_string().contains("More than one row returned"));
    assert_eq!(
        db.execute_one("select x from t order by x").unwrap().rows,
        [vec![Int(1)], vec![Int(2)]]
    );
    db.execute_one(
        "update t set x=(select k+x from (values (4),(5)) s(k) limit 1)
         where (select x limit 0) is null",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select x from t order by x").unwrap().rows,
        [vec![Int(5)], vec![Int(6)]]
    );
}

#[test]
fn update_scalar_applies_group_limits_before_cardinality_checks() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); insert into t values (1),(2);
         update t set x=((select x+1 from range(2) limit 2) limit 1)
         where ((select x) limit 0) is null;",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select x from t order by x").unwrap().rows,
        [vec![Int(2)], vec![Int(3)]]
    );
}

#[test]
fn nested_scalar_and_exists_share_update_scopes() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); insert into t values (1),(2);
         update t set x=(select (select k+t.x) from (values (10)) s(k)
                         where exists(select 1 where k=10 and x=2));",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select x from t order by x nulls first")
            .unwrap()
            .rows,
        [vec![Null], vec![Int(12)]]
    );
}

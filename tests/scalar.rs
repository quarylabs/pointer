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
fn correlated_exists_binds_without_running_unused_inputs() {
    let mut db = Session::default();
    for sql in [
        "select exists(select t.i where false limit -1) from range(1) t(i)",
        "select exists(select t.i from range(1::double) limit 0) from range(1) t(i)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    let result = db
        .execute_one(
            "select i, exists(select i from (select 2147483648::int) s),
                exists(select i where (select 1 from range(2))=1 limit 0)
             from range(2) t(i) order by i",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![BigInt(0), Bool(true), Bool(false)],
            vec![BigInt(1), Bool(true), Bool(false)]
        ]
    );
    assert!(
        db.execute_one("select exists(select t.missing limit 0) from range(2) t(i)")
            .is_err()
    );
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
fn qualify_exists_only_evaluates_required_aliases() {
    let mut db = Session::default();
    let query = |inner: &str| {
        format!(
            "select cast(s as int) j,row_number() over(order by i) r
        from (values(1,'1'),(2,'bad')) t(i,s) qualify exists({inner})"
        )
    };
    for inner in [
        "select j where i=1",
        "select 1 where exists(select j where i=1)",
    ] {
        assert_eq!(
            db.execute_one(&query(inner)).unwrap().rows,
            [[Int(1), Int(1)]]
        );
    }
    for inner in ["select j where false", "select 1 where j=1 limit 0"] {
        assert!(db.execute_one(&query(inner)).unwrap().rows.is_empty());
    }
    let empty = query("select 1 from range(0) where j=2");
    assert!(db.execute_one(&empty).is_err());
    assert!(
        db.execute_one(&empty.replace("cast(s", "cast('bad'"))
            .unwrap()
            .rows
            .is_empty()
    );
    assert!(db.execute_one(&query("select r where false")).is_err());
}

#[test]
fn qualify_reuses_correlated_alias_across_predicates_and_projection() {
    let mut db = Session::default();
    let sql = "select exists(select 1 from range(1000) b(j) where j=999 and i>=0) e,
               row_number() over(order by i) r from range(1000) a(i) qualify e and e";
    let result = db.execute_one(sql).unwrap();
    assert_eq!(result.rows.len(), 1000);
    assert!(result.rows.iter().all(|row| row[0] == Bool(true)));
    assert_eq!(
        db.execute_one(&sql.replace("range(1000) a", "range(1001) a"))
            .unwrap_err(),
        "cross product limit"
    );
}

#[test]
fn correlated_exists_charges_only_visited_pairs_per_execution() {
    let mut db = Session::default();
    let sql = "select count(*) from range(1001) t(i) where exists(
        select 1 from range(1000) u(j) where j=0 and i>=0)";
    assert_eq!(db.execute_one(sql).unwrap().rows, [[BigInt(1001)]]);
    let late = sql.replace("i>=0", "i=1000");
    let exact = late.replace("range(1001)", "range(1000)");
    db.execute_one(&format!("prepare p as {exact}")).unwrap();
    for _ in 0..2 {
        assert_eq!(db.execute_one("execute p").unwrap().rows, [[BigInt(0)]]);
    }
    assert_eq!(db.execute_one(&late).unwrap_err(), "cross product limit");
    let disjoint = sql
        .replace("where exists", "where not exists")
        .replace("j=0 and i>=0", "j=i+1000");
    assert_eq!(
        db.execute_one(&disjoint).unwrap_err(),
        "cross product limit"
    );
}

#[test]
fn qualify_exists_resolves_expression_aliases_after_source_columns() {
    let mut db = Session::default();
    let sql = "select i+1 j,row_number() over(order by i) r from range(3) t(i)
               qualify exists(select 1 where j=2)";
    assert_eq!(db.execute_one(sql).unwrap().rows, [[BigInt(2), Int(2)]]);
    assert!(db.execute_one(&sql.replace("j=2", "r=2")).is_err());
    let shadow = sql.replace("select 1 where", "select 1 from (values(2)) v(j) where");
    assert_eq!(db.execute_one(&shadow).unwrap().rows.len(), 3);
    assert_eq!(
        db.execute_one(&shadow.replace("j=2", "alias.j=2"))
            .unwrap()
            .rows,
        [[BigInt(2), Int(2)]]
    );
    let nested = "select i+1 j from range(3) t(i) qualify row_number() over(order by i)>0
                  and exists(select 1 where exists(select 1 where j=2))";
    assert_eq!(db.execute_one(nested).unwrap().rows, [[BigInt(2)]]);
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
fn ordered_exists_preserves_aggregate_slots() {
    let result = Session::default()
        .execute_one(
            "select exists(select count(*), sum(i) from range(3) t(i) order by 2),
                exists(select sum(cast('bad' as int)), count(*) as n from range(3) order by n)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true), Bool(true)]]);
}

#[test]
fn grouped_exists_keeps_required_sort_keys() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select exists((select 1 as n, cast('bad' as int) order by 1) order by n)")
            .unwrap()
            .rows,
        [vec![Bool(true)]]
    );
    assert_eq!(
        db.execute_one("select exists((select 1, cast('bad' as int) order by 2) order by 1)")
            .unwrap()
            .rows,
        [vec![Bool(true)]]
    );
    for sql in [
        "select exists((select 1, cast('bad' as int) order by 2 limit 1) order by 1)",
        "select exists(((select 1, cast('bad' as int) order by 2) limit 1) order by 1)",
        "select exists((((select 1, cast('bad' as int) order by 2)) offset 0) order by 1)",
        "select exists((select 1, cast('bad' as int) order by 1) order by 2)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn exists_prunes_only_unreferenced_scalar_inputs() {
    let mut db = Session::default();
    let out = db.execute_one(
        "select exists(select 1, (select 1 union all select 2) order by 1),
                exists(select (select 1 union all select 2) as unused from range(1) qualify row_number() over()=1),
                exists((select (select cast('bad' as int)) as x, 1 as n) order by n)"
    ).unwrap();
    assert_eq!(out.rows, [vec![Bool(true); 3]]);
    for sql in [
        "select exists(select 1, (select 1 union all select 2) order by 2)",
        "select exists(select (select 1 union all select 2) as n order by n)",
        "select exists(select (select 1 union all select 2) as n from range(1) qualify row_number() over()=1 and n=1)",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .contains("More than one row"),
            "{sql}"
        );
    }
}

#[test]
fn exists_aggregate_order_ordinals() {
    let mut db = Session::default();
    for key in ["1", "2", "2 desc", "1, 2", "all"] {
        let sql = format!("select exists(select count(*),count(*) order by {key})");
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            [vec![Bool(true)]],
            "{sql}"
        );
    }
    for key in ["0", "3", "2, 3"] {
        let sql = format!("select exists(select count(*),count(*) order by {key})");
        assert!(
            db.execute_one(&sql)
                .unwrap_err()
                .contains("ORDER BY position out of range"),
            "{sql}"
        );
    }
}

#[test]
fn negation_widens_constants_but_not_scalar_inputs() {
    let mut db = Session::default();
    for (ty, min) in [
        ("int", i32::MIN as i128),
        ("bigint", i64::MIN as i128),
        ("hugeint", i128::MIN),
    ] {
        let value = format!("({min})::{ty}");
        for arg in [
            format!("(select {value})"),
            format!("(select a from (values ({value})) t(a))"),
            format!("((select {value}) + 0::{ty})"),
        ] {
            let sql = format!("select -{arg}");
            assert_eq!(
                db.execute_one(&sql).unwrap_err(),
                "integer overflow",
                "{sql}"
            );
        }
        let sql = format!("select -(select {value} where false), exists(select -(select {value}))");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Null, Bool(true)]]);
    }
    let out = db
        .execute_one(
            "select -(-2147483648)::int, -(-9223372036854775808)::bigint, -(select -2147483647)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            BigInt(2147483648),
            HugeInt(9223372036854775808),
            Int(i32::MAX)
        ]]
    );
}

#[test]
fn constant_casts_and_empty_scalars_bind_without_executing_dead_inputs() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select if(1::int, 1, (select 1 from range(2))),
                if(0::int, (select 2147483648::int), 2),
                (select (select 2147483648::int) where false),
                (select (select 1 from range(2)) where 1=2),
                (select 2147483648::int limit 0),
                (select count(*) where false)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Int(1), Int(2), Null, Null, Null, BigInt(0)]]
    );
    for sql in [
        "select if(0::int, 1, (select 1 from range(2)))",
        "select if(1::int, 1, (select missing))",
        "select (select (select missing) where false)",
        "select (select (select 1,2) where false)",
        "select (select missing limit 0)",
        "select (select (select 2147483648::int) where true)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn exists_prunes_derived_values_but_keeps_source_dependencies() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select exists(select 1 from (select 2147483648::int) s),
                exists(select * from (select (select 1 from range(2))) s),
                exists(select 1 from (select 2147483648::int) s where false),
                exists(select 1 from (select 2147483648::int where false) s)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Bool(true), Bool(true), Bool(false), Bool(false)]]
    );
    for sql in [
        "select exists(select 1 from (select missing) s)",
        "select exists(select 1 from (select 2147483648::int as a) s where a>0)",
        "select exists(select 1 from (select 2147483648::int order by 1) s)",
        "select exists(select 1 from (select 1 where 2147483648::int>0) s)",
        "select exists(select a from (select 2147483648::int as a) s order by 1)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn update_scalars_read_computed_derived_values() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int, y int); insert into t values (1,0);
         update t set x=(select x+n from (select 40+1 as n) a),
                      y=(select n from (select 3+4 as n) b where true);",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(42), Int(7)]]
    );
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

#[test]
fn empty_subqueries_still_validate_pagination() {
    let mut db = Session::default();
    for sql in [
        "select (select 1 limit 0 offset -1)",
        "select exists(select 1 where false limit -1)",
        "select (select 1 where false offset 1-2)",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "expected nonnegative row count",
            "{sql}"
        );
    }
}

#[test]
fn empty_subqueries_still_validate_range_types() {
    let mut db = Session::default();
    for sql in [
        "select exists(select 1 from range(1::double) where false)",
        "select 1 in (select 1 from range(1::hugeint) limit 0)",
        "select (select 1 from generate_series(1,null::hugeint) where false)",
        "select (select 1 from generate_series(1, true) limit 0)",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err(),
            "expected integer range bound",
            "{sql}"
        );
    }
}

#[test]
fn coalesce_skips_only_inline_scalar_arithmetic() {
    let mut db = Session::default();
    for (ty, max) in [
        ("int", i32::MAX as i128),
        ("bigint", i64::MAX as i128),
        ("hugeint", i128::MAX),
    ] {
        let expr = format!("{max}::{ty}+1::{ty}");
        for call in ["coalesce(1,", "coalesce(null, 1,", "ifnull(1,"] {
            let sql = format!("select {call} (select {expr}))");
            assert_eq!(
                db.execute_one(&sql).unwrap().rows[0][0],
                match ty {
                    "int" => Int(1),
                    "bigint" => BigInt(1),
                    _ => HugeInt(1),
                },
                "{sql}"
            );
        }
        for sql in [
            format!("select coalesce(null, (select {expr}))"),
            format!("select coalesce(1, (select {expr} from range(1)))"),
            format!("select coalesce(1, (select {expr} order by 1))"),
        ] {
            assert_eq!(
                db.execute_one(&sql).unwrap_err(),
                "integer overflow",
                "{sql}"
            );
        }
    }
    for sql in [
        "select coalesce(1,(select 'bad'::int))",
        "select coalesce(1,(select 2147483648::int))",
        "select coalesce(1,(select missing+1))",
        "select coalesce(1,(select 1+2,3))",
        "select coalesce(1,(select 1+2 where 'bad'::int=1))",
        "select coalesce(1,(select 1+2 from range(2)))",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn coalesce_widening_cast_keeps_the_scalar_live() {
    let mut db = Session::default();
    for prior in ["1::bigint", "null,1::bigint", "1::double", "2147483648"] {
        let sql = format!("select coalesce({prior},(select 2147483647+1))");
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            "integer overflow",
            "{sql}"
        );
    }
    assert_eq!(
        db.execute_one("select coalesce(null,1::int,(select 2147483647+1))")
            .unwrap()
            .rows,
        [[Int(1)]]
    );
    assert!(
        db.execute_one("select coalesce(1,(select missing+1))")
            .is_err()
    );
}

#[test]
fn skipped_pagination_binds_without_raising_conversion_errors() {
    let mut db = Session::default();
    db.execute("create table t(i int)").unwrap();
    for page in ["limit", "offset"] {
        let sql = format!("create table if not exists t as select 1 {page} 'bad'::int");
        db.execute(&sql).unwrap();
        assert!(db.execute(&format!("select 1 {page} 'bad'::int")).is_err());
    }
    assert_eq!(
        db.execute_one("select (select 1 limit 0 offset 'bad'::int)")
            .unwrap()
            .rows,
        [[Null]]
    );
}

#[test]
fn nested_coalesce_arithmetic_preserves_cardinality_when_widened() {
    let mut db = Session::default();
    let scalar = "(select (select 1 from range(2))+1)";
    assert_eq!(
        db.execute_one(&format!("select coalesce(1,{scalar})"))
            .unwrap()
            .rows,
        [[Int(1)]]
    );
    for prior in ["1::bigint", "null"] {
        assert!(
            db.execute_one(&format!("select coalesce({prior},{scalar})"))
                .unwrap_err()
                .contains("More than one row")
        );
    }
}

#[test]
fn nested_narrow_arithmetic_distinguishes_literals_from_explicit_integers() {
    let mut db = Session::default();
    for (ty, prior) in [("tinyint", 128), ("smallint", 32768)] {
        let nested = format!("(select 1::{ty} from range(2))");
        for sum in [format!("{nested}+1"), format!("1+{nested}")] {
            let sql = format!("select coalesce({prior},(select {sum}))");
            assert!(
                db.execute_one(&sql)
                    .unwrap_err()
                    .contains("More than one row"),
                "{sql}"
            );
        }
        for rhs in ["1::integer".to_string(), prior.to_string()] {
            let sql = format!("select coalesce({prior},(select {nested}+{rhs}))");
            assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(prior)]], "{sql}");
        }
    }
}

#[test]
fn nested_scalar_width_controls_coalesce_inlining() {
    let mut db = Session::default();
    let scalar = "(select (select 1 from range(2))+1)";
    for prior in ["1::int", "null,1", "2147483647"] {
        let sql = format!("select coalesce({prior},{scalar})");
        assert!(db.execute_one(&sql).is_ok(), "{sql}");
    }
    let sql = format!("select coalesce(2147483648,{scalar})");
    assert!(
        db.execute_one(&sql)
            .unwrap_err()
            .contains("More than one row")
    );
}

#[test]
fn later_coalesce_arguments_can_widen_scalar_projections() {
    let mut db = Session::default();
    for scalar in [
        "(select 2147483647+1)",
        "(select (select 1 from range(2))+1)",
    ] {
        let sql = format!("select coalesce(1,{scalar},1::bigint)");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
        let sql = format!("select coalesce(1,{scalar},1::int)");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(1)]]);
    }
}

#[test]
fn coalesce_skips_wrapped_scalar_arithmetic_unless_widened() {
    let mut db = Session::default();
    for expr in [
        "(select 2147483647+1)+1",
        "abs((select 2147483647+1))",
        "1+(select 1 from range(2))",
    ] {
        let sql = format!("select coalesce(1,{expr})");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(1)]], "{sql}");
        for sql in [
            format!("select coalesce(1::bigint,{expr})"),
            format!("select coalesce(null,{expr})"),
        ] {
            assert!(db.execute_one(&sql).is_err(), "{sql}");
        }
    }
}

#[test]
fn constant_nullif_preserves_coalesce_short_circuit() {
    let mut db = Session::default();
    for prior in ["1,nullif(1,1)", "nullif(1,2)"] {
        let sql = format!("select coalesce({prior},(select 2147483647+1))");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(1)]]);
    }
    assert!(
        db.execute_one("select coalesce(nullif(1,1),(select 2147483647+1))")
            .is_err()
    );
}

#[test]
fn set_operation_pagination_rejects_subquery_inputs() {
    let mut db = Session::default();
    for page in [
        "limit (select 1)",
        "offset (select 1)",
        "limit if(1 in (select 1),1,0)",
    ] {
        let sql = format!("select 1 union all select 2 {page}");
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            "Subquery in LIMIT/OFFSET not supported in set operation"
        );
    }
    assert_eq!(
        db.execute_one("select (select 1) union all select 2 limit 1")
            .unwrap()
            .rows,
        [[Int(1)]]
    );
}

#[test]
fn scalar_where_precedes_projection_within_each_union_branch() {
    let mut db = Session::default();
    for condition in ["false", "(select false)", "(select 1=2)"] {
        let sql = format!("select (select 'bad'::int) where {condition}");
        assert!(db.execute_one(&sql).unwrap().rows.is_empty());
        assert_eq!(
            db.execute_one(&format!("{sql} union all select 1"))
                .unwrap()
                .rows,
            [[Int(1)]]
        );
    }
    let err = db
        .execute_one("select (select 'bad'::int) where (select (values(true),(false)))")
        .unwrap_err();
    assert!(err.contains("More than one row"), "{err}");
    for sql in [
        "select (select missing) where (select false)",
        "select (select 1,2) where false",
        "select (select 'bad'::int) where (select true)",
        "select count(*),(select 1 from range(2)) where false",
        "select (select 1 from range(2)) where (select false from range(1))",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn qualify_first_row_number_only_needs_derived_row_presence() {
    let mut db = Session::default();
    for expr in ["(select 'bad'::int)", "(values (1),(2))"] {
        let sql = format!(
            "select row_number() over(order by i) as r from (select {expr} as i) t qualify r=1"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(1)]]);
        for live in [
            sql.replace("r=1", "r=2"),
            sql.replace("by i", "by missing"),
            sql.replace("r=1", "r>0"),
        ] {
            assert!(db.execute_one(&live).is_err(), "{live}");
        }
    }
}

#[test]
fn coalesce_comparisons_and_negated_scalars_are_live() {
    let mut db = Session::default();
    for sql in [
        "select coalesce(true,(select 1 from range(2))=1)",
        "select ifnull(false,(select (select 1 from range(2))=1))",
        "select coalesce(1,-(select 1 from range(2)))",
        "select coalesce(1,(select -(select 1 from range(2))))",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .contains("More than one row"),
            "{sql}"
        );
    }
    assert_eq!(
        db.execute_one("select coalesce(1,-(select 2147483647+1))")
            .unwrap_err(),
        "integer overflow"
    );
}

#[test]
fn trailing_integer_literals_must_fit_the_scalar_width() {
    let mut db = Session::default();
    let sql = "select coalesce(1,(select 2147483647+1),2147483647)";
    assert_eq!(db.execute_one(sql).unwrap().rows, [[Int(1)]]);
    let sql = "select coalesce(1,(select 2147483647+1),2147483648)";
    assert_eq!(db.execute_one(sql).unwrap_err(), "integer overflow");
}

#[test]
fn qualify_source_alias_after_wildcard_takes_precedence_over_rank() {
    let mut db = Session::default();
    for star in ["*", "v.*"] {
        let sql = format!(
            "select row_number() over(order by i) as r \
             from (select {star}, 1 as r from (values (1,2),(2,3)) v(i,j)) t(i,k) qualify r=1"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(1)], [Int(2)]]);
    }
}

#[test]
fn invalid_set_pagination_does_not_cancel_a_preceding_commit() {
    for prefix in ["", "prepare p as "] {
        for page in ["limit", "offset"] {
            let mut db = Session::default();
            let mut peer = db.connect();
            db.execute("create table t(i int); begin; insert into t values(1)")
                .unwrap();
            let batch = format!("commit; {prefix}select 1 union all select 2 {page} (select 1)");
            assert_eq!(
                db.execute(&batch).unwrap_err(),
                "Subquery in LIMIT/OFFSET not supported in set operation"
            );
            assert_eq!(
                peer.execute_one("select * from t").unwrap().rows,
                [[Int(1)]]
            );
            assert!(db.execute_one("execute p").is_err());
        }
    }
}

#[test]
fn scalar_filter_conjunctions_skip_only_folded_projections() {
    let mut db = Session::default();
    for condition in [
        "(select false) and true",
        "(select false) and (select true)",
        "(select true) and (select false)",
        "(select false limit 1)",
    ] {
        let sql = format!("select (select 'bad'::int) where {condition}");
        assert!(db.execute_one(&sql).unwrap().rows.is_empty());
        assert!(
            db.execute_one(&sql.replace("'bad'::int", "missing"))
                .is_err()
        );
    }
    for condition in [
        "(select false limit 0)",
        "(select false limit 2)",
        "(select true) and true",
    ] {
        let sql = format!("select (select 'bad'::int) where {condition}");
        assert_eq!(db.execute_one(&sql).unwrap_err(), "invalid numeric cast");
    }
}

#[test]
fn first_rank_allows_literals_but_retains_membership_inputs() {
    let mut db = Session::default();
    let sql = "select 7,row_number() over(order by i) r from (select (select 'bad'::int) as i) t qualify r=1";
    assert_eq!(db.execute_one(sql).unwrap().rows, [[Int(7), Int(1)]]);
    assert!(db.execute_one(&sql.replace("7,", "i,")).is_err());
    assert!(
        db.execute_one(&sql.replace("(select 'bad'", "1 in (select 'bad'"))
            .is_err()
    );
}

#[test]
fn nonliteral_coalesce_fallbacks_use_bound_widths() {
    let mut db = Session::default();
    db.execute("create table t(i int, b bigint); insert into t values(2,2)")
        .unwrap();
    for arg in [
        "(select 2147483647+1)",
        "(select (select 1 from range(2))+1)",
        "(select 1 from range(2))+1",
    ] {
        for (fallback, source) in [
            ("i", " from (values(2)) v(i)"),
            ("t.i", " from t"),
            ("abs(i)", " from t"),
            ("i+1", " from t"),
            ("(select 2)", ""),
        ] {
            let sql = format!("select coalesce(1,{arg},{fallback}){source}");
            assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(1)]], "{sql}");
        }
        for fallback in [
            "b",
            "(select 2::bigint)",
            "(select 2 from range(1))",
            "(select 2 limit 2)",
            "i+1::bigint",
            "(select 2 from range(2))",
            "missing",
        ] {
            let sql = format!("select coalesce(1,{arg},{fallback}) from t");
            assert!(db.execute_one(&sql).is_err(), "{sql}");
        }
    }
}

#[test]
fn coalesce_fallbacks_bind_to_their_own_select() {
    let mut db = Session::default();
    let expr = "coalesce(1,(select 2147483647+1),i)";
    let sql = format!(
        "select distinct {expr} from (values(1)) v(i) union all select 2 from (values(2)) v(i) where {expr}=1"
    );
    assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(1)], [Int(2)]]);
    assert_eq!(
        db.execute_one(&sql.replace("values(2)", "values(2::bigint)"))
            .unwrap_err(),
        "integer overflow"
    );
}

#[test]
fn exists_resolves_coalesce_width_in_the_nearest_matching_scope() {
    let mut db = Session::default();
    let sql = "select exists(select 1 where coalesce(1,(select 2147483647+1),v.i,-(-2147483648)::int)=1) from (values(1)) v(i)";
    assert_eq!(db.execute_one(sql).unwrap_err(), "integer overflow");
    assert_eq!(
        db.execute_one(&sql.replace("2147483648", "2147483647"))
            .unwrap()
            .rows,
        [[Bool(true)]]
    );
    for sql in [
        "select exists(select 1 from (values(1::int)) v(i) where coalesce(1,(select 2147483647+1),i)=1)",
        "select exists(select 1 where coalesce(1,(select 2147483647+1),v.i)=1) from (values(1::int)) v(i)",
        "select exists(select 1 where exists(select 1 where coalesce(1,(select 2147483647+1),v.i)=1)) from (values(1::int)) v(i)",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [[Bool(true)]]);
        assert!(
            db.execute_one(&sql.replace("::int", "::bigint"))
                .unwrap_err()
                .contains("overflow")
        );
    }
}

#[test]
fn update_resolves_coalesce_width_in_target_and_nested_scopes() {
    for expr in [
        "coalesce(1,(select 2147483647+1),v.x)",
        "(select coalesce(1,(select 2147483647+1),v.x))",
        "(select (select coalesce(1,(select 2147483647+1),v.x)))",
    ] {
        let mut db = Session::default();
        db.execute("create table t(x int); insert into t values (2); create table w(x bigint); insert into w values (2)").unwrap();
        db.execute_one(&format!("update t as v set x={expr}"))
            .unwrap();
        assert_eq!(db.execute_one("select x from t").unwrap().rows, [[Int(1)]]);
        assert!(
            db.execute_one(&format!("update w as v set x={expr}"))
                .unwrap_err()
                .contains("overflow")
        );
    }
}

#[test]
fn update_join_resolves_scalar_fallback_before_binding_on() {
    let mut db = Session::default();
    db.execute(
        "create table t(x bigint); insert into t values (2);
                create table s(x int); insert into s values (1);
                create table r(y int); insert into r values (1);
                update t set x=3 from s join r on coalesce(1,(select 2147483647+1),x)=r.y;",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select x from t").unwrap().rows,
        [[BigInt(3)]]
    );
}

#[test]
fn single_row_scalar_with_explicit_zero_offset_can_fold() {
    let mut db = Session::default();
    for offset in ["0", "1-1", "null"] {
        let sql =
            format!("select (select 'bad'::int) where (select false limit 1 offset {offset})");
        assert!(db.execute_one(&sql).unwrap().rows.is_empty());
        assert!(
            db.execute_one(&sql.replace("'bad'::int", "missing"))
                .is_err()
        );
    }
    for page in [
        "offset 0",
        "limit 2 offset 0",
        "limit 1 offset 1",
        "limit 1 offset -1",
        "limit 1 offset missing",
    ] {
        let sql = format!("select (select 'bad'::int) where (select false {page})");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
}

#[test]
fn first_rank_keeps_constant_siblings_live() {
    let mut db = Session::default();
    let sql = "select 7::bigint,row_number() over(order by i) r from (select (select 'bad'::int) i) t qualify r=1";
    assert_eq!(db.execute_one(sql).unwrap().rows, [[BigInt(7), Int(1)]]);
    for live in [
        sql.replace("7::bigint", "i::int"),
        sql.replace("7::bigint", "missing"),
        sql.replace("7::bigint", "2147483647+1"),
        sql.replace("r=1", "r=2"),
        sql.replace("by i", "by missing"),
    ] {
        assert!(db.execute_one(&live).is_err(), "{live}");
    }
}

#[test]
fn coalesce_respects_negation_and_conditional_fallback_widths() {
    let mut db = Session::default();
    for fallback in [
        "(select -(-2147483648)::int)",
        "-(-2147483648)::int",
        "case when true then 1 else 2::bigint end",
    ] {
        let sql = format!("select coalesce(1,(select 2147483647+1),{fallback})");
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            "integer overflow",
            "{sql}"
        );
    }
    for fallback in [
        "(select -(-2147483647)::int)",
        "(select 1)",
        "case when true then 1 else 2 end",
    ] {
        let sql = format!("select coalesce(1,(select 2147483647+1),{fallback})");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(1)]], "{sql}");
    }
}

#[test]
fn first_rank_preserves_membership_filters_without_evaluating_unused_keys() {
    let mut db = Session::default();
    let sql = "select row_number() over(order by i) r from (select (select 'bad'::int) i where 1 in (select 1)) t qualify r=1";
    assert_eq!(db.execute_one(sql).unwrap().rows, [[Int(1)]]);
    assert!(
        db.execute_one(&sql.replace("in (select 1)", "in (select 2)"))
            .unwrap()
            .rows
            .is_empty()
    );
    for expr in ["missing", "'bad'::int"] {
        assert!(
            db.execute_one(&sql.replace("in (select 1)", &format!("in (select {expr})")))
                .is_err()
        );
    }
}

#[test]
fn deferred_coalesce_keeps_selective_integer_filters() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values(1),(2),(3)")
        .unwrap();
    let sql = "select i,coalesce(1,(select 2147483647+1),i) from t where i=2";
    assert_eq!(db.execute_one(sql).unwrap().rows, [[Int(2), Int(1)]]);
    assert!(
        db.execute_one(&sql.replace("i=2", "i=4"))
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn qualify_shadowed_rank_keeps_keys_only_for_matching_sources() {
    let mut db = Session::default();
    for key in [
        "'bad'::int",
        "(select 'bad'::int)",
        "(select 1 from range(2))",
    ] {
        let sql = format!(
            "select row_number() over(order by i) r from (select {key} i,2 r) t qualify r=1"
        );
        for pred in ["r=1", "1=t.r", "r<=1"] {
            assert!(
                db.execute_one(&sql.replace("r=1", pred))
                    .unwrap()
                    .rows
                    .is_empty()
            );
        }
        assert!(db.execute_one(&sql.replace("r=1", "r=2")).is_err());
        assert!(db.execute_one(&sql.replace("by i", "by missing")).is_err());
        assert!(db.execute_one(&sql.replace(key, "missing")).is_err());
    }
}

#[test]
fn first_rank_scalar_siblings_still_evaluate() {
    let mut db = Session::default();
    let sql = "select (select 7),row_number() over(order by i) r from (select (select 'bad'::int) i) t qualify r=1";
    assert_eq!(db.execute_one(sql).unwrap().rows, [[Int(7), Int(1)]]);
    assert_eq!(
        db.execute_one(&sql.replace("(select 7)", "(select 7)+1"))
            .unwrap()
            .rows,
        [[Int(8), Int(1)]]
    );
    let err = db
        .execute_one(&sql.replace("select 7", "select 7 from range(2)"))
        .unwrap_err();
    assert!(err.contains("More than one row"));
    for live in [
        "i",
        "(select missing)",
        "(select 'bad'::int)",
        "(select 7)+i",
    ] {
        assert!(db.execute_one(&sql.replace("(select 7)", live)).is_err());
    }
}

#[test]
fn filtered_constant_sources_skip_widened_coalesce_without_hiding_errors() {
    let mut db = Session::default();
    for source in [
        "(select 2::bigint i) t",
        "(values(2::bigint)) t(i)",
        "(select 2::bigint j) t(i)",
    ] {
        for arg in [
            "(select 2147483647+1)",
            "(select (select 1 from range(2))+1)",
        ] {
            let sql = format!("select coalesce(1,{arg},i) from {source} where i=3");
            assert!(db.execute_one(&sql).unwrap().rows.is_empty());
            assert!(db.execute_one(&sql.replace("i=3", "i=2")).is_err());
            assert!(
                db.execute_one(&sql.replace(arg, "(select missing)"))
                    .is_err()
            );
        }
    }
    let sql = "select coalesce(1,(select 2147483647+1),i) from (values(2::bigint),(4::bigint)) t(i) where i=3";
    assert_eq!(db.execute_one(sql).unwrap_err(), "integer overflow");
}

#[test]
fn qualify_only_discards_correlated_inputs_for_rejected_source_rows() {
    let mut db = Session::default();
    for op in ["exists", "not exists"] {
        let sql = format!(
            "select {op}(select 1 where t.i=2),row_number() over(order by i) r from (select 'bad'::int i,2 r) t qualify r=1"
        );
        assert!(db.execute_one(&sql).unwrap().rows.is_empty());
        assert!(db.execute_one(&sql.replace("t.i", "t.missing")).is_err());
        assert!(db.execute_one(&sql.replace("r=1", "r=2")).is_err());
        let live = sql.replace(",2 r", "");
        assert!(db.execute_one(&live).is_err());
        assert_eq!(
            db.execute_one(&live.replace("'bad'::int", "2"))
                .unwrap()
                .rows,
            [[Bool(op == "exists"), Int(1)]]
        );
        assert_eq!(
            db.execute_one(&live.replace("t.i", "2")).unwrap().rows,
            [[Bool(op == "exists"), Int(1)]]
        );
    }
}

#[test]
fn negation_widens_after_narrow_literal_arithmetic() {
    let mut db = Session::default();
    for (ty, max) in [("tinyint", 127), ("smallint", 32767)] {
        let prefix = format!("select coalesce(1,(select {max}::{ty}+1),");
        for tail in [
            format!("-(-{max}::{ty}-1)"),
            format!("(select -(-{max}::{ty}-1))"),
        ] {
            let sql = format!("{prefix}{tail})");
            assert_eq!(
                db.execute_one(&sql).unwrap_err(),
                "integer overflow",
                "{sql}"
            );
            assert!(matches!(
                db.execute_one(&sql.replace("-1)", "-0)")).unwrap().rows[0][0],
                TinyInt(1) | SmallInt(1)
            ));
        }
    }
}

#[test]
fn leading_arithmetic_uses_bound_width_before_scalar_pruning() {
    let mut db = Session::default();
    for (ty, expected) in [("tinyint", TinyInt(2)), ("smallint", SmallInt(2))] {
        let scalar = format!("(select (select 1::{ty} from range(2))+1)");
        for prior in [format!("1::{ty}+1"), format!("1+1::{ty}")] {
            let sql = format!("select coalesce({prior},{scalar})");
            assert_eq!(db.execute_one(&sql).unwrap().rows, [[expected.clone()]]);
        }
        let sql = format!("select coalesce(1::{ty}+1::int,{scalar})");
        assert!(
            db.execute_one(&sql)
                .unwrap_err()
                .contains("More than one row")
        );
    }
}

#[test]
fn correlated_extrema_filter_each_outer_row_and_keep_ties() {
    let mut db = Session::default();
    db.execute_one("create table grades as from (values (1,2),(1,3),(1,3),(2,4),(2,null)) g(k,v)")
        .unwrap();
    for (function, expected) in [
        ("min", vec![vec![Int(1), Int(2)], vec![Int(2), Int(4)]]),
        (
            "max",
            vec![
                vec![Int(1), Int(3)],
                vec![Int(1), Int(3)],
                vec![Int(2), Int(4)],
            ],
        ),
    ] {
        let sql = format!(
            "select * from grades o where v = (
            select {function}(v) from grades i where k=o.k and k<o.v limit 1
        ) order by 1"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, expected);
    }
}

#[test]
fn correlated_min_over_join_binds_local_columns_first() {
    let mut db = Session::default();
    db.execute(
        "create table t as from (values (1,22),(1,21),(2,22)) v(id,x);
                create table u as from (values (1,44),(2,42)) v(id,y);",
    )
    .unwrap();
    let rows = db
        .execute_one(
            "select * from t,u where t.id=u.id and x*y=(
        select min(x*y) from t a,u where a.id=t.id and a.id=u.id
    ) order by 1",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Int(1), Int(21), Int(1), Int(44)],
            vec![Int(2), Int(22), Int(2), Int(42)]
        ]
    );
}

#[test]
fn correlated_extrema_handle_empty_null_and_coalesced_join_keys() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select k from (values (1),(2),(3),(null)) o(k)
        where (select max(v) from (values (1,5),(2,null),(null,8)) i(k,v)
               where i.k=o.k) is null order by 1",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(2)], vec![Int(3)], vec![Null]]);
    let rows = db
        .execute_one(
            "select k from (values (1),(2)) o(k)
        where k=(select min(k) from (values (1)) a(k) full join (values (2)) b(k)
                 using(k) where k=o.k) order by 1",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(1)], vec![Int(2)]]);
}

#[test]
fn parenthesized_limit_applies_after_correlated_reduction() {
    let rows = Session::default()
        .execute_one(
            "select o.k from (values (1),(2)) o(k)
         where o.k=((select min(i.k) from (values (2),(1)) i(k) where i.k>=o.k) limit 1)
           and ((select max(i.k) from (values (1),(2)) i(k) where i.k=o.k) limit 0) is null
         order by 1",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(1)], vec![Int(2)]]);
}

#[test]
fn derived_union_sum_coerces_values_before_reducing() {
    let rows = Session::default()
        .execute_one(
            "select (select sum(x) from (select true union all select 2) u(x)),
                (select sum(x) from (select o.i union all select 0::float) u(x))
         from (values (16777217)) o(i)",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![HugeInt(3), Real(16777216.0)]]);
}

#[test]
fn discarded_sum_still_executes_independent_union_inputs() {
    let mut db = Session::default();
    for arm in ["select 1 where 'bad'::int = 1", "select 'bad'::int"] {
        assert!(db.execute_one(&format!(
            "select case when false then (select sum(x) from ({arm} union all select 2) u(x)) else 0 end"
        )).unwrap_err().to_string().contains("invalid numeric cast"));
    }
    assert_eq!(db.execute_one(
        "select case when false then (select sum('bad'::int+x) from (select 1 union all select 2) u(x)) else 0 end"
    ).unwrap().rows,[vec![HugeInt(0)]]);
}

#[test]
fn derived_union_cte_shadows_outer_source_without_hiding_outer_slots() {
    let rows = Session::default()
        .execute_one(
            "with nums as (select 100 as i)
         select (select sum(x) from (
             with nums as (select 7 as i)
             select i from nums union all select o.i
         ) t(x)), i from nums o",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![HugeInt(107), Int(100)]]);
}

#[test]
fn independent_union_sums_preserve_seeded_stream_order() {
    let mut db = Session::default();
    for (query, expected) in [
        (
            "select sum(random()) from (with nums as (select 1 as i)
          select i from nums union all select 2) t(x)",
            1.4208285457150938,
        ),
        (
            "select sum(x) from (with nums as (select 1 as i)
          select random() from nums union all select 2*r from (select random() as r) u) t(x)",
            1.6307413837483358,
        ),
    ] {
        db.execute("set threads=1; select setseed(0.42)").unwrap();
        assert_eq!(
            db.execute_one(&format!("select ({query})")).unwrap().rows,
            [vec![Real(expected)]]
        );
    }
}

#[test]
fn derived_union_sum_binds_every_arm_per_row() {
    let mut db = Session::default();
    for arms in [
        "select o.i union all select 1 union all select 2",
        "select 1 union all select o.i union all select 2",
        "select 1 union all select 2 union all select o.i",
    ] {
        let result = db
            .execute_one(&format!(
                "select (select sum(x) from ({arms}) u(x))
             from (values (null), (1), (2), (3)) o(i)"
            ))
            .unwrap();
        assert_eq!(
            result.rows,
            [
                vec![HugeInt(3)],
                vec![HugeInt(4)],
                vec![HugeInt(5)],
                vec![HugeInt(6)]
            ]
        );
    }
}

#[test]
fn derived_union_uses_arm_scopes_and_limits_the_sum_not_the_inputs() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select
            (select sum(u.x) from (select i from (values (7),(8)) l(i)
              union all select o.i union all select i) u(x) limit 1),
            (select sum(x) from (select o.i as x union all select o.i where false) u),
            (select sum(x) from (select o.i union all select 3) u(x) limit 0),
            (select sum(x) from (select i from (values (4),(5)) l(i) where i > o.i
              union all select o.i where false) u(x)),
            (select sum(x) from (select o.i from (values (8)) o(i) union all select o.i) u(x)),
            (select sum(x) from (select o.i union all select 0.5::double) u(x))
         from (values (1),(6),(null)) o(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![
                HugeInt(17),
                HugeInt(1),
                Null,
                HugeInt(9),
                HugeInt(9),
                Real(1.5)
            ],
            vec![HugeInt(27), HugeInt(6), Null, Null, HugeInt(14), Real(6.5)],
            vec![HugeInt(15), Null, Null, Null, HugeInt(8), Real(0.5)],
        ]
    );
    assert!(
        db.execute_one(
            "select (select sum(x) from (select o.i union all select missing) u(x) limit 0)
         from (values (1)) o(i) where false"
        )
        .unwrap_err()
        .to_string()
        .contains("unknown column missing")
    );
}

#[test]
fn correlated_reduction_keeps_in_query_across_binding_retry() {
    let rows = Session::default()
        .execute_one(
            "select ((select min(k) from (values (1),(2)) v(k)
                      where k in (select 2) and k>i) limit 1)
             from range(3) t(i) order by 1",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [[Int(2)], [Int(2)], [Null]]);
}

#[test]
fn correlated_average_resets_per_row_and_limits_the_result() {
    let mut db = Session::default();
    db.execute_one(
        "create table samples as from (values (1,1),(1,null),(1,6),(2,8),(3,null)) i(k,v)",
    )
    .unwrap();
    let rows = db
        .execute_one(
            "select o.k, o.v from (values (1,3),(1,4),(2,7),(3,4)) o(k,v)
         where o.v <= ((select avg(i.v) from samples i where i.k=o.k) limit 1)
         order by 1",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(1), Int(3)], vec![Int(2), Int(7)]]);
    let rows = db
        .execute_one(
            "select o.k, (select avg(v) from samples i where i.k=o.k limit 1),
            (select avg(v) from samples i where i.k=o.k limit 0)
            from (values (1),(2),(3),(4)) o(k) order by 1",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Int(1), Real(3.5), Null],
            vec![Int(2), Real(8.0), Null],
            vec![Int(3), Null, Null],
            vec![Int(4), Null, Null],
        ]
    );
}

#[test]
fn correlated_aggregate_reserves_random_stream_only_after_alias_validation() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.42)").unwrap();
    let scalar = "(select min(random()) from (values (1)) v(k) where v.k=i)";
    let rejected = format!(
        "select {scalar} e, row_number() over(order by i) r from range(2) t(i) qualify e>0"
    );
    assert_eq!(
        db.execute_one(&rejected).unwrap_err(),
        "alias e has side effects"
    );
    let live = format!("select {scalar} from range(2) t(i) order by 1");
    assert_eq!(
        db.execute_one(&live).unwrap().rows,
        [[Real(0.747204143391125)], [Null]]
    );
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [[Real(0.44176862017860546)]]
    );
}

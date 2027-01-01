use pointer::Session;

#[test]
fn row_number_is_bigint_in_derived_and_stored_projections() {
    use pointer::Value::{BigInt, Text};
    let mut db = Session::default();
    for count in [0, 2] {
        db.execute_one(&format!(
            "create table t{count} as select rn from
             (select row_number() over () as rn from range({count})) s"
        ))
        .unwrap();
        let schema = db.execute_one(&format!("describe t{count}")).unwrap();
        assert_eq!(schema.rows[0][1], Text("BIGINT".into()));
    }
    assert_eq!(
        db.execute_one("select rn from t2 order by rn")
            .unwrap()
            .rows,
        [vec![BigInt(1)], vec![BigInt(2)]]
    );
}

#[test]
fn row_number_arithmetic_widens_in_qualify_and_outer_queries() {
    check(
        "select rn + 2147483647 from (select row_number() over () as rn
         qualify row_number() over () + 2147483647 > 0) s",
        &["2147483648"],
    );
}

#[test]
fn input_order_breaks_ties_without_splitting_computed_peers() {
    let out = Session::default()
        .execute_one(
            "select i,
                row_number() over (partition by p order by i%6),
                rank() over (partition by p order by i%6),
                dense_rank() over (partition by p order by i%6)
             from (select i, i%2 as p from range(120) t(i)) s order by i",
        )
        .unwrap();
    assert_eq!(out.rows.len(), 120);
    for (i, row) in out.rows.iter().enumerate() {
        let group = (i % 6) / 2;
        let rank = group * 20 + 1;
        assert_eq!(
            row.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [i, rank + i / 6, rank, group + 1].map(|n| n.to_string())
        );
    }
}

#[test]
fn qualify_ranks_after_where_before_outer_sort_and_limit() {
    check(
        "select i, row_number() over (partition by i%2 order by i desc) as rn
           from range(10) t(i) where i < 7 qualify rn <= 2 order by i limit 3",
        &["3,2", "4,2", "5,1"],
    );
}

#[test]
fn qualify_hidden_windows_keep_peers_and_do_not_change_schema() {
    check(
        "select * from (values (1,3),(2,3),(3,2),(4,null)) t(id,v)
           qualify rank() over (order by v desc) = 1
           and (dense_rank() over (order by v nulls first) + 1) = 4 order by id",
        &["1,3", "2,3"],
    );
    check(
        "select 8 qualify row_number() over () = 1 union all select 9",
        &["8", "9"],
    );
    check(
        "select * from (select i from range(5) t(i)
           qualify row_number() over (order by i desc) <= 2) s order by i",
        &["3", "4"],
    );
}

#[test]
fn qualify_aliases_source_columns_and_null_predicates() {
    check(
        "select i+1 as x, rank() over (order by i) as r from range(6) t(i)
           qualify alias.r = x and row_number() over () > 2 and t.i < 4 order by r",
        &["3,3", "4,4"],
    );
    check(
        "select row_number() over () as i from range(4) t(i)
           qualify i = 1 and alias.i = 2",
        &["2"],
    );
    check(
        "select row_number() over () as r from range(3) qualify r = null",
        &[],
    );
    check(
        "select i from range(0) t(i) qualify rank() over () = 1",
        &[],
    );
}

#[test]
fn qualify_does_not_evaluate_unneeded_projections_on_rejected_rows() {
    check(
        "select cast(s as int) as n from (values ('1'), ('bad')) t(s)
           qualify row_number() over () = 1 and (n > 0 and n < 2)",
        &["1"],
    );
    check(
        "select cast(s as int) as n from (values ('1'), ('bad')) t(s)
           qualify row_number() over () = 1",
        &["1"],
    );
}

#[test]
fn qualify_rejects_missing_ambiguous_and_nested_windows() {
    for sql in [
        "select 1 qualify true",
        "select * from (select rank() over () as r) s qualify r = 1",
        "select 1 qualify rank() over (order by missing) = 1",
        "select row_number() over () as r qualify missing = 1",
        "select rank() over () as r, 1 as r qualify r = 1",
        "select 1 qualify rank() over (order by rank() over ()) = 1",
        "select 1 qualify row_number() over () = 1 order by 2",
        "select row_number() over () as r from range(2) where r = 1 qualify true",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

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
fn partitions_reset_and_null_peers_leave_rank_gaps() {
    check(
        "select id,
           row_number() over (partition by a,b order by v desc) as rn,
           rank() over (partition by a,b order by v desc),
           dense_rank() over (partition by a,b order by v desc)
           from (values (1,null,1,null), (2,1,1,5), (3,null,1,7),
                        (4,null,2,2), (5,null,1,7), (6,null,1,null),
                        (7,1,1,8)) as t(id,a,b,v) order by id",
        &[
            "1,3,3,2", "2,2,2,2", "3,1,1,1", "4,1,1,1", "5,2,1,1", "6,4,3,2", "7,1,1,1",
        ],
    );
}

#[test]
fn independent_windows_use_all_keys_and_explicit_null_placement() {
    check(
        "select id,
           rank() over (order by a asc nulls last, b desc nulls first),
           dense_rank() over (order by a desc nulls first, b asc nulls last),
           row_number() over () from (values
           (1,1,2),(2,null,1),(3,1,null),(4,1,7),(5,1,null)) as t(id,a,b) order by id",
        &["1,4,2,1", "2,5,1,2", "3,1,4,3", "4,3,3,4", "5,1,4,5"],
    );
}

#[test]
fn where_precedes_ranking_and_outer_order_and_limit_follow_it() {
    check(
        "select i, row_number() over (partition by i % 2 order by -i) as rn
           from range(8) as t(i) where i < 6 order by rn desc, i limit 2",
        &["0,3", "1,3"],
    );
    check(
        "select * from (select i, rank() over (order by i) as r
           from range(4) as t(i)) as s where r > 2 order by i",
        &["2,3", "3,4"],
    );
}

#[test]
fn without_order_all_partition_rows_are_peers() {
    check(
        "select row_number() over (partition by i%2), rank() over (),
           dense_rank() over (partition by i%2) from range(4) as t(i)",
        &["1,1,1", "1,1,1", "2,1,1", "2,1,1"],
    );
    check(
        "select row_number() over (), rank() over (), dense_rank() over ()",
        &["1,1,1"],
    );
    check("select row_number() over () from range(0)", &[]);
}

#[test]
fn numeric_peers_follow_sort_equality_not_rust_equality() {
    check(
        "select rank() over (order by v), dense_rank() over (order by v)
           from (values (0/0), (1/0), (0/0), (null), (0), (-0.0)) as t(v)",
        &["4,3", "3,2", "4,3", "6,4", "1,1", "1,1"],
    );
}

#[test]
fn partition_and_peer_state_span_large_inputs() {
    check(
        "select i, row_number() over (partition by i%2 order by i%4),
           rank() over (partition by i%2 order by i%4),
           dense_rank() over (partition by i%2 order by i%4)
           from range(40000) as t(i) order by i desc limit 2",
        &["39999,20000,10001,2", "39998,20000,10001,2"],
    );
}

#[test]
fn reject_invalid_or_unsupported_forms_even_on_empty_input() {
    for sql in [
        "select rank()",
        "select rank(1) over ()",
        "select row_number() over (partition by missing) from range(0)",
        "select dense_rank() over (order by missing) from range(0)",
        "select rank() over (order by 1 nulls)",
        "select rank() over (order by row_number() over ())",
        "select rank() over (), count(*) from range(3)",
        "select i, rank() over () from range(3) as t(i) group by i",
        "select 1 where row_number() over () = 1",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn prepared_qualify_rebinds_parameters_before_limited_table_sort() {
    let mut db = Session::default();
    db.execute(
        "create table t as select i from range(5) t(i);
         prepare p as select * from t qualify row_number() over (order by i desc) <= $1
         order by i limit 1;
         prepare q as select i, rank() over (order by i) as r from t qualify r = ?",
    )
    .unwrap();
    use pointer::Value::{BigInt, Int};
    for (sql, expected) in [
        ("execute p(2)", vec![BigInt(3)]),
        ("execute p(1)", vec![BigInt(4)]),
        ("execute q(3)", vec![BigInt(2), Int(3)]),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [expected]);
    }
}

#[test]
fn qualify_not_between_binds_alias_and_source_after_hidden_rank() {
    check(
        "select i, rank() over (order by i) as r from range(5) t(i)
         qualify not (r between i and 3) and row_number() over (order by i desc) <= 3
         order by i",
        &["3,4", "4,5"],
    );
}

#[test]
fn update_from_uses_only_qualified_source_rows() {
    use pointer::Value::Int;
    let mut db = Session::default();
    db.execute(
        "create table t(id int, v int);
         insert into t values (1,0),(2,0);
         update t set v=s.n from (
             select k,n from (values (1,4),(1,9),(2,7)) src(k,n)
             qualify row_number() over (partition by k order by n desc) = 1
         ) s where t.id=s.k",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select id,v from t order by id")
            .unwrap()
            .rows,
        [vec![Int(1), Int(9)], vec![Int(2), Int(7)]]
    );
}

#[test]
fn qualify_disjunction_binds_regex_alias_after_hidden_rank() {
    check(
        "select s as label from (values ('a'), ('b'), ('c')) t(s)
         qualify row_number() over (order by s) = 1 or regexp_matches(label, '^c')
         order by label",
        &["a", "c"],
    );
}

#[test]
fn qualify_like_binds_source_after_hidden_rank() {
    check(
        "select cast(s as int) as n from (values ('1'), ('bad'), ('3')) t(s)
         qualify (row_number() over () = 1 and n > 0) or s like '3'",
        &["1", "3"],
    );
}

#[test]
fn qualify_ilike_binds_aliases_in_all_operands() {
    check(
        "select s as label, 'a!_%' as pat, '!' as esc
         from (values ('A_b'), ('abc'), (null)) t(s)
         qualify row_number() over () > 0 and label ilike alias.pat escape esc",
        &["A_b,a!_%,!"],
    );
}

#[test]
fn qualify_disjunction_skips_alias_behind_false_guard() {
    check(
        "select cast(s as int) as n from (values ('1'), ('bad'), ('3')) t(s)
         qualify (row_number() over () = 1 and n > 0) or s = '3'",
        &["1", "3"],
    );
}

#[test]
fn percent_rank_uses_first_peer_and_full_partition_size() {
    check(
        "select id, percent_rank() over (partition by p order by v desc nulls first)
         from (values (1,null,3),(2,1,5),(3,null,null),(4,null,3),(5,1,4),
                      (6,2,0),(7,null,null),(8,null,1)) t(id,p,v) order by id",
        &[
            "1,0.5", "2,0.0", "3,0.0", "4,0.5", "5,1.0", "6,0.0", "7,0.0", "8,1.0",
        ],
    );
    check(
        "select percent_rank() over () from range(2)",
        &["0.0", "0.0"],
    );
    check("select percent_rank() over () from range(0)", &[]);
}

#[test]
fn percent_rank_keeps_fractions_in_qualify_and_derived_tables() {
    check(
        "select i, r from (select i, percent_rank() over (order by i) as r
         from range(6) t(i) where i < 5 qualify r > 0
         and percent_rank() over (order by i desc) > 0.5) s order by i",
        &["1,0.25"],
    );
    check(
        "select percent_rank() over (order by i)
         from (select * from range(0) t(i) union all select * from range(3) t(i))
         order by 1 desc",
        &["1.0", "0.5", "0.0"],
    );
}

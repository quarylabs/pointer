use pointer::Session;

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
fn aggregate_filters_preserve_window_rows_and_hidden_counts() {
    check(
        "select i, sum(i) filter (where i=2) over (partition by i%2),
                avg(i) filter (i>1) over ()
         from range(4) t(i) qualify count(*) filter (where i<2) over () = 2 order by i",
        &["0,2,2.5", "1,NULL,2.5", "2,2,2.5", "3,NULL,2.5"],
    );
}

#[test]
fn repeated_cte_references_keep_partition_averages_independent() {
    check(
        "with w as (
            select i, avg(i) over (partition by i%2) as a from range(5) t(i)
            qualify i > a and count(*) over () = 5
         ) select * from w union all select * from w order by i",
        &["3,2.0", "3,2.0", "4,2.0", "4,2.0"],
    );
}

#[test]
fn aggregates_repeat_on_original_rows_and_ignore_null_arguments() {
    check(
        "select id, count(*) over (partition by k), count(v) over (partition by k),
           sum(v) over (partition by k), min(v) over (partition by k),
           max(v) over (partition by k), avg(v) over (partition by k), count() over ()
           from (values (1,null,3),(2,1,null),(3,null,null),(4,1,null),(5,null,6)) t(id,k,v)",
        &[
            "1,3,2,9,3,6,4.5,5",
            "2,2,0,NULL,NULL,NULL,NULL,5",
            "3,3,2,9,3,6,4.5,5",
            "4,2,0,NULL,NULL,NULL,NULL,5",
            "5,3,2,9,3,6,4.5,5",
        ],
    );
    check(
        "select min(s) over (), max(s) over () from (values ('z'),('a')) t(s)",
        &["a,z", "a,z"],
    );
}

#[test]
fn windows_share_wide_integer_reductions() {
    check(
        "select sum(v) over (), avg(v) over ()
         from (values (9223372036854775807),(-9223372036854775806)) t(v)",
        &["1,0.5", "1,0.5"],
    );
    check(
        "select sum(v) over () from (values (9223372036854775807),(1)) t(v)",
        &["9223372036854775808", "9223372036854775808"],
    );
}

#[test]
fn qualify_binds_hidden_extremum_as_text() {
    check(
        "select id from (values (1,'a'), (2,'z')) t(id,s)
         qualify max(s) over () like 'z%' order by id",
        &["1", "2"],
    );
}

#[test]
fn aggregates_see_filtered_rows_before_qualify_and_limit() {
    check(
        "select i, sum(i+1) over (partition by i%2, 1) as total,
           row_number() over (partition by i%2 order by i desc) as rn
           from range(8) t(i) where i < 5
           qualify total > 5 and rn = 1 and count(*) over () = 5 order by i limit 1",
        &["3,6,1"],
    );
    check(
        "select i from range(5) t(i) qualify i > avg(i) over ()",
        &["3", "4"],
    );
}

#[test]
fn empty_windows_do_not_create_an_aggregate_row() {
    check(
        "select count(*) over (), sum(i) over (), avg(i) over () from range(0) t(i)",
        &[],
    );
    check("select count(*) over () from range(2) where false", &[]);
    check(
        "select count(*), sum(i), min(i) from range(0) t(i)",
        &["0,NULL,NULL"],
    );
    check(
        "select count(null) over (), sum(null) over (), avg(null) over ()",
        &["0,NULL,NULL"],
    );
}

#[test]
fn reject_invalid_aggregate_windows_before_execution() {
    for sql in [
        "select sum(missing) over () from range(0)",
        "select avg('bad') over () from range(0)",
        "select 1 from range(0) qualify min(missing) over () = 1",
        "select count(*) over (), sum(1)",
        "select count(*) over (order by 1)",
        "select avg(1) over (order by 1)",
        "select min(1) over (order by 1)",
        "select sum(distinct 1) over ()",
        "select product(1) over ()",
        "select count(1) over (partition by 1 rows 1 preceding)",
        "select sum(1) over (rows unbounded following)",
        "select sum(1) over (rows between current row and 1 preceding)",
        "select sum(1) over (rows between 1 following and current row)",
        "select sum(1) over (rows between current row and unbounded preceding)",
        "select sum(1) over (rows 1.5 preceding)",
        "select sum(1) over (rows -1 preceding)",
        "select sum(1) over (rows between 1 preceding and current row exclude ties)",
        "select min(1) over (range between unbounded preceding and current row)",
        "select count(*) over (groups current row)",
        "select sum(rank() over ()) over ()",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn window_extrema_widen_before_outer_arithmetic() {
    check(
        "select m + 1 from (select min(v) over () as m
           from (values (2147483647),(2147483648.0)) t(v)) s",
        &["2147483648.0", "2147483648.0"],
    );
}

#[test]
fn list_extrema_order_prefixes_and_null_elements() {
    check(
        "select min(xs) over (), max(xs) over ()
         from (select regexp_extract_all(s, '(a)?b', 1) as xs
               from (values ('abab'),('ab'),('b')) t(s)) lists limit 1",
        &["[a],[NULL]"],
    );
}

#[test]
fn qualify_shares_list_extrema_until_filtering() {
    let sql = format!(
        "select max(regexp_extract_all(case when i=0 then '{}' end, '.')) over ()
         from range(4000) t(i) qualify i=0",
        "a".repeat(1024)
    );
    let result = Session::default().execute_one(&sql).unwrap();
    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0][0],
        pointer::Value::TextList(vec![Some("a".into()); 1024])
    );
}

#[test]
fn qualify_shares_large_text_extrema_until_filtering() {
    let mut db = Session::default();
    db.execute_one("create table docs as select i as id, 'a' as body from range(50000) t(i)")
        .unwrap();
    db.execute_one(&format!(
        "insert into docs values (50000,'{}')",
        "z".repeat(16384)
    ))
    .unwrap();
    let result = db
        .execute_one("select id from docs qualify max(body) over () = body")
        .unwrap();
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0][0].to_string(), "50000");
    check(
        "select id, min(s) over (partition by k) as lo
         from (values (1,1,'b'),(2,2,null),(3,1,'a'),(4,2,'c')) t(id,k,s)
         qualify lo = s and max(s) over (partition by k) >= lo",
        &["3,a", "4,c"],
    );
}

#[test]
fn rows_break_ties_without_changing_default_peers() {
    check(
        "select sum(v) over (order by k),
                sum(v) over (order by k rows unbounded preceding),
                sum(v) over (order by k rows between 1 preceding and current row)
         from (values (1,2),(1,3),(2,7)) t(k,v)",
        &["5,2,2", "5,5,5", "12,12,10"],
    );
}

#[test]
fn rows_clip_to_each_partition_and_restore_input_order() {
    check(
        "select sum(v) over (partition by g rows 1 preceding),
                sum(v) over (partition by g order by k desc rows unbounded preceding)
         from (values (1,1,2),(2,1,null),(1,3,3),(2,2,4),(1,2,7)) t(g,k,v)",
        &["2,12", "NULL,4", "5,3", "4,4", "10,10"],
    );
    check(
        "select i from range(6) t(i) where i > 0
         qualify sum(i) over (order by i rows 1 preceding) > 4 order by i limit 2",
        &["3", "4"],
    );
}

#[test]
fn rows_empty_and_all_null_frames_return_null() {
    check(
        "select sum(v) over (rows between 2 preceding and 1 preceding),
                sum(v) over (rows between 1 following and unbounded following),
                sum(v) over (rows between 1 preceding and 2 preceding),
                sum(v) over (rows between current row and 9223372036854775807 following)
         from (values (5),(null),(null),(2)) t(v)",
        &[
            "NULL,2,NULL,7",
            "5,2,NULL,2",
            "5,2,NULL,2",
            "NULL,NULL,NULL,2",
        ],
    );
    check(
        "select sum(i) over (rows current row) from range(0) t(i)",
        &[],
    );
}

#[test]
fn rows_use_wide_integer_and_independent_float_totals() {
    check(
        "select sum(v) over (rows 1 preceding), sum(v > 0) over (rows 1 preceding)
         from (values (2147483647),(2147483647),(-1)) t(v)",
        &["2147483647,1", "4294967294,2", "2147483646,1"],
    );
    check(
        "select sum(v) over (rows 1 preceding)
         from (values (1e30),(1.0),(2.0)) t(v)",
        &["1e30", "1e30", "3.0"],
    );
}

#[test]
fn rows_count_filtered_positions_but_not_their_values() {
    check(
        "select i, sum(i) filter (where i%3=1) over (order by i rows 1 preceding)
         from range(5) t(i) order by i",
        &["0,NULL", "1,1", "2,1", "3,NULL", "4,4"],
    );
}

#[test]
fn ordered_filters_keep_excluded_peers_and_empty_prefixes() {
    check(
        "select id, sum(v) filter (where v>0) over (order by k),
                max(v) filter (v>0) over (order by k)
         from (values (1,1,-1),(2,2,-2),(3,2,5),(4,3,null),(5,4,3)) t(id,k,v)
         order by id",
        &["1,NULL,NULL", "2,5,5", "3,5,5", "4,5,5", "5,8,5"],
    );
}

#[test]
fn ordered_wide_sum_and_whole_partition_average() {
    check(
        "select id, sum(v) over (order by k), avg(v) over ()
         from (values (1,2,1),(2,1,2147483647),(3,2,2),(4,3,null)) t(id,k,v)
         order by id",
        &[
            "1,2147483650,715827883.3333334",
            "2,2147483647,715827883.3333334",
            "3,2147483650,715827883.3333334",
            "4,2147483650,715827883.3333334",
        ],
    );
}

#[test]
fn ordered_aggregates_include_peers_and_restore_input_slots() {
    check(
        "select id, sum(v) over (partition by p order by k),
           max(v) over (partition by p order by k),
           sum(v) over (partition by p order by k, id desc)
         from (values (1,null,2,3),(2,1,2,5),(3,null,1,null),
                      (4,null,2,7),(5,1,1,2),(6,null,3,-1)) t(id,p,k,v)",
        &[
            "1,10,7,10",
            "2,7,5,7",
            "3,NULL,NULL,NULL",
            "4,10,7,7",
            "5,2,2,2",
            "6,9,7,9",
        ],
    );
}

#[test]
fn null_order_changes_the_frame_not_peer_equality() {
    check(
        "select sum(v) over (order by k desc),
                sum(v) over (order by k desc nulls first),
                max(v) over (order by k nulls last)
         from (values (null,4),(1,1),(null,8),(2,2)) t(k,v)",
        &["15,12,8", "3,15,1", "15,12,8", "2,14,2"],
    );
}

#[test]
fn qualify_sees_complete_peer_groups_after_where() {
    check(
        "select id, max(s) over (order by k) as best
         from (values (1,2,'b'),(2,1,'a'),(3,2,'c'),(4,3,'a'),(5,1,'z')) t(id,k,s)
         where id < 5 qualify best = 'c' and sum(id) over (order by k) = 6
           and max(s) over (order by k) = best order by id desc",
        &["3,c", "1,c"],
    );
    check("select sum(1) over (order by i) from range(0) t(i)", &[]);
    for sql in [
        "select max(1) over (order by 1 rows unbounded preceding)",
        "select max(1) over (order by 1 range current row)",
        "select sum(1) over (order by missing) from range(0)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn mixed_extrema_preserve_signed_zero_across_partitions() {
    check(
        "select p, max(v) over (partition by p order by p) as m
         from (values (1,0.0),(2,0.0 * -1),(3,'x')) t(p,v)
         where p < 3 qualify 1 / m < 0",
        &["2,-0.0"],
    );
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
fn window_aliases_bind_case_insensitively_and_keep_catalog_spelling() {
    check(
        "select total from (select sum(i) over () as Total from range(3) t(i)
           qualify Total between 2 and 4) s limit 1",
        &["3"],
    );
    let mut db = Session::default();
    db.execute_one("create table w as select count(*) over () as RowCount")
        .unwrap();
    assert_eq!(
        db.execute_one("describe w").unwrap().rows[0][0].to_string(),
        "RowCount"
    );
}

#[test]
fn derived_window_aliases_keep_declared_case_through_ctas() {
    let mut db = Session::default();
    db.execute_one("create table w as select * from (select row_number() over () as RowNum, count(*) over () as RowCount) t").unwrap();
    let columns = db.execute_one("describe w").unwrap().rows;
    assert_eq!(columns[0][0].to_string(), "RowNum");
    assert_eq!(columns[1][0].to_string(), "RowCount");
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

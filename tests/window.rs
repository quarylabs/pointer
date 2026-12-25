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

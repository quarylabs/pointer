use pointer::{Session, Value::*};

#[test]
fn count_expressions_share_the_filtered_snapshot() {
    let mut db = Session::default();
    db.execute("create table t(x int); insert into t values (1),(1),(2),(null); begin transaction; insert into t values (3)").unwrap();
    let result = db
        .execute_one(
            "select count(*), count(*) + 1 as next_n, 2 * (count() - count(x)),
                count(distinct x) = 2, count(x) > count(distinct x), 7, min(x)
         from t where x < 3 or x is null",
        )
        .unwrap();
    assert_eq!(result.names[1], "next_n");
    assert_eq!(
        result.rows,
        [vec![
            BigInt(4),
            BigInt(5),
            BigInt(2),
            Bool(true),
            Bool(true),
            Int(7),
            Int(1)
        ]]
    );
    let query = "select count(*) - 1 from t";
    assert_eq!(db.execute_one(query).unwrap().rows, [vec![BigInt(4)]]);
    db.execute_one("rollback").unwrap();
    assert_eq!(db.execute_one(query).unwrap().rows, [vec![BigInt(3)]]);
}

#[test]
fn grouped_counts_use_independent_states_and_the_bound_key() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select k, k + count(*) as n, count(x) - count(distinct x) as repeats,
                count(*) = count(x) as complete, count(distinct x) as d
         from (values (1,2),(1,2),(2,2),(2,null),(null,null)) t(k,x)
         group by k order by n desc",
        )
        .unwrap();
    assert_eq!(result.names, ["k", "n", "repeats", "complete", "d"]);
    assert_eq!(
        result.rows,
        [
            vec![Int(2), BigInt(4), BigInt(0), Bool(false), BigInt(1)],
            vec![Int(1), BigInt(3), BigInt(1), Bool(true), BigInt(1)],
            vec![Null, Null, BigInt(0), Bool(false), BigInt(0)],
        ]
    );
}

#[test]
fn empty_input_and_derived_types() {
    let mut db = Session::default();
    db.execute_one("create table counts as select count(*) + 1 as n, 0 = count(distinct i) as empty, count(i) / 2 as ratio from range(0) t(i)").unwrap();
    assert_eq!(
        db.execute_one("select * from counts").unwrap().rows,
        [vec![BigInt(1), Bool(true), Real(0.0)]]
    );
    assert!(
        db.execute_one("select count(*) + 1 from range(0) t(i) group by i")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn unfiltered_counts_preserve_constants_and_finish_reductions() {
    let result = Session::default()
        .execute(
            "select 7, count(*) from range(2);
                  select count(*) + 2147483647, case when count(*) > 0 then avg(x) else 0 end,
                         arg_max(x, y) + count(x) from (values (1,5),(3,4)) t(x,y)",
        )
        .unwrap();
    assert_eq!(result[0].rows, [vec![Int(7), BigInt(2)]]);
    assert_eq!(
        result[1].rows,
        [vec![BigInt(2147483649), Real(2.0), BigInt(3)]]
    );
}

#[test]
fn nested_membership_preserves_outer_aggregate_slots() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select count(*) in (select count(*) from range(2)) and count(x) = 1,
                1 in (select 1) from (values (1),(null)) t(x)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true), Bool(true)]]);
    assert!(db.execute_one("select 1 in (values (count(*)))").is_err());
}

#[test]
fn scalar_subqueries_and_exists_keep_only_required_computed_aggregates() {
    let mut db = Session::default();
    let result = db.execute_one(
        "select (select count(*) + 1 from range(2)) + count(*),
                exists(select count(*) + cast('bad' as int), count(*) + 1 as n from range(3) order by n),
                exists(select sum(cast('bad' as int)) + 1),
                exists(select count(*) + cast('bad' as int) from range(2) t(i) group by i)
         from range(3)"
    ).unwrap();
    assert_eq!(
        result.rows,
        [vec![BigInt(6), Bool(true), Bool(true), Bool(true)]]
    );
    assert!(
        db.execute_one(
            "select exists(select count(*) + cast('bad' as int) as n from range(3) order by n)"
        )
        .is_err()
    );
}

#[test]
fn seeded_streams_skip_unused_counts_and_follow_projection_order() {
    let batch = Session::default()
        .execute(
            "select setseed(0.42);
             select exists(select count(random()) + random());
             select random(), count(*) + random(), count(random()) from range(2);
             select random()",
        )
        .unwrap();
    assert_eq!(batch[1].rows, [vec![Bool(true)]]);
    assert_eq!(
        batch[2].rows,
        [vec![
            Real(0.44176862017860546),
            Real(2.182564707786881),
            BigInt(2)
        ]]
    );
    assert_eq!(batch[3].rows, [vec![Real(0.7935885720545943)]]);
}

#[test]
fn invalid_count_projections_fail() {
    let mut db = Session::default();
    for sql in [
        "select count(*) + i from range(0) t(i)",
        "select count(*) + x from range(0) t(i), range(1) s(x) group by i",
        "select count(missing) + 1 from range(0)",
        "select count(count(*)) + 1",
        "select getvariable(count(*))",
        "select count(distinct *) + 1",
        "select count(*) + 'word'",
        "select count(*) + 9223372036854775807",
        "select 1 where count(*) > 0",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn scalar_operators_receive_the_declared_aggregate_type() {
    let result = Session::default()
        .execute_one("select min(x) // count(*) from (values (3),(4.5)) t(x)")
        .unwrap();
    assert_eq!(result.rows, [vec![Real(1.5)]]);
}

#[test]
fn like_binds_the_group_key_in_the_completed_projection() {
    let result = Session::default()
        .execute_one(
            "select count(*) > 0 and k like 'a%' from (values (1,'abc')) t(i,k) group by k",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true)]]);
}

#[test]
fn global_scalar_seed_runs_after_filter() {
    let batch = Session::default()
        .execute(
            "select setseed(0.42), count(*) from range(2) where setseed(0.1) is null;
                  select random()",
        )
        .unwrap();
    assert_eq!(batch[0].rows, [vec![Null, BigInt(2)]]);
    assert_eq!(batch[1].rows, [vec![Real(0.747204143391125)]]);
}

#[test]
fn weighted_average_macros_reject_filter_before_execution() {
    for sql in [
        "select weighted_avg(1, cast('bad' as int)) filter (where false) + 1",
        "select wavg(1, 2) filter (where true)",
    ] {
        assert!(
            Session::default()
                .execute_one(sql)
                .unwrap_err()
                .contains("FILTER")
        );
    }
}

#[test]
fn filtered_counts_keep_independent_predicates_in_expressions() {
    let result = Session::default()
        .execute_one(
            "select count(*) filter (where i < 4) - count(distinct i) filter (i < 1),
                    count(*) filter (where false) + 1 from range(6) t(i)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![BigInt(3), BigInt(1)]]);
}

#[test]
fn hidden_group_key_sorts_completed_counts_without_leaking_state() {
    let result = Session::default()
        .execute_one(
            "select count(*) + count(x) as n from (values (2),(1),(2)) t(x) group by x order by x",
        )
        .unwrap();
    assert_eq!(result.names, ["n"]);
    assert_eq!(result.rows, [vec![BigInt(2)], vec![BigInt(4)]]);
}

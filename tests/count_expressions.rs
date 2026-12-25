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
            Int(4),
            Int(5),
            Int(2),
            Bool(true),
            Bool(true),
            Int(7),
            Int(1)
        ]]
    );
    let query = "select count(*) - 1 from t";
    assert_eq!(db.execute_one(query).unwrap().rows, [vec![Int(4)]]);
    db.execute_one("rollback").unwrap();
    assert_eq!(db.execute_one(query).unwrap().rows, [vec![Int(3)]]);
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
            vec![Int(2), Int(4), Int(0), Bool(false), Int(1)],
            vec![Int(1), Int(3), Int(1), Bool(true), Int(1)],
            vec![Null, Null, Int(0), Bool(false), Int(0)],
        ]
    );
}

#[test]
fn empty_input_and_derived_types() {
    let mut db = Session::default();
    db.execute_one("create table counts as select count(*) + 1 as n, 0 = count(distinct i) as empty, count(i) / 2 as ratio from range(0) t(i)").unwrap();
    assert_eq!(
        db.execute_one("select * from counts").unwrap().rows,
        [vec![Int(1), Bool(true), Real(0.0)]]
    );
    assert!(
        db.execute_one("select count(*) + 1 from range(0) t(i) group by i")
            .unwrap()
            .rows
            .is_empty()
    );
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
        "select count(*) + 2147483647",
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

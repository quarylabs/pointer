use pointer::{Session, Value::*};

#[test]
fn exists_keeps_repeated_group_sorts_without_evaluating_unused_projection() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select exists(select (select 1 union all select 2) from (values(1),(2)) t(i)
             group by i+i order by i+i, t.i+i offset 1)"
        )
        .unwrap()
        .rows,
        [vec![Bool(true)]]
    );
}

#[test]
fn repeated_keys_bind_to_slots_and_preserve_aggregate_inputs() {
    let mut db = Session::default();
    db.execute("create table t(j integer); insert into t values (5),(4),(5),(null)")
        .unwrap();
    for projection in ["j * 2", "t.j * 2"] {
        for key in ["j * 2", "t.j * 2"] {
            for order in ["j * 2", "t.j * 2", "k"] {
                let sql = format!(
                    "select {projection} k, sum(j), j*2 from t group by {key} order by {order}"
                );
                assert_eq!(
                    db.execute_one(&sql).unwrap().rows,
                    [
                        vec![Int(8), HugeInt(4), Int(8)],
                        vec![Int(10), HugeInt(10), Int(10)],
                        vec![Null, Null, Null],
                    ],
                    "{sql}"
                );
            }
        }
    }
    assert_eq!(
        db.execute_one(
            "select abs(j) k,abs(t.j) from t group by k order by abs(j) desc nulls first limit 2"
        )
        .unwrap()
        .rows,
        [vec![Null, Null], vec![Int(5), Int(5)]]
    );
}

#[test]
fn hidden_computed_keys_are_not_result_columns_or_distinct_inputs() {
    let mut db = Session::default();
    db.execute("create table t(i integer); insert into t values (2),(1),(1),(null)")
        .unwrap();
    let result = db
        .execute_one("select count(*) n from t group by i+i order by t.i+i desc nulls last, i+i")
        .unwrap();
    assert_eq!(result.names, ["n"]);
    assert_eq!(
        result.rows,
        [vec![BigInt(1)], vec![BigInt(2)], vec![BigInt(1)]]
    );
    assert_eq!(
        db.execute_one("select distinct count(*) n from t group by i+i order by i+i")
            .unwrap()
            .rows,
        [vec![BigInt(2)], vec![BigInt(1)]]
    );
    assert!(
        db.execute_one("select count(*) from t group by i+i order by i+i,2")
            .is_err()
    );
}

#[test]
fn binding_rejects_near_matches_even_without_rows() {
    let mut db = Session::default();
    db.execute_one("create table t(i integer,j integer)")
        .unwrap();
    for sql in [
        "select concat(i,-0.0) from t group by concat(i,0.0)",
        "select i from t group by i*2",
        "select i*3 from t group by i*2",
        "select i+2 from t group by i*2",
        "select 2*i from t group by i*2",
        "select i*2 from t group by i*2 order by j*2",
        "select i*2 from t group by i*2 order by missing.i*2",
        "select a.i*2 from t a,t b group by b.i*2",
        "select i*2 from t a,t b group by a.i*2",
        "select cast(i as bigint) from t group by cast(i as double)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn matching_variable_keys_use_names_not_values() {
    let mut db = Session::default();
    db.execute("set variable x=2; set variable y=2; create table t(i integer); insert into t values (2),(1)").unwrap();
    assert_eq!(db.execute_one("select i*getvariable('x') from t group by i*getvariable('x') order by i*getvariable('x')").unwrap().rows,[vec![Int(2)],vec![Int(4)]]);
    assert!(
        db.execute_one("select i*getvariable('x') from t group by i*getvariable('y')")
            .is_err()
    );
}

#[test]
fn grouped_sorts_distinguish_cast_from_quoted_aliases() {
    let mut db = Session::default();
    db.execute("create table t(i integer); insert into t values (1),(2)")
        .unwrap();
    for order in ["cast", "CAST desc", "cast nulls first"] {
        let sql = format!("select i as cast from t group by i order by {order}");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one(r#"select i as cast from t group by i order by "cast" desc"#)
            .unwrap()
            .rows,
        [vec![Int(2)], vec![Int(1)]]
    );
    assert_eq!(
        db.execute_one("select cast(i as bigint) from t group by cast(i as bigint) order by cast(t.i as bigint) desc")
            .unwrap().rows,
        [vec![BigInt(2)], vec![BigInt(1)]]
    );
}

#[test]
fn nulls_is_an_operand_unless_it_starts_a_placement_clause() {
    assert_eq!(
        Session::default()
            .execute_one(
                "select count(*) from (values (true),(false),(true)) t(nulls)
             group by not nulls order by not nulls nulls last"
            )
            .unwrap()
            .rows,
        [vec![BigInt(2)], vec![BigInt(1)]]
    );
}

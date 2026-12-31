use pointer::{Session, Value::*};

#[test]
fn cube_keeps_distinct_inputs_and_real_nulls_separate_from_subtotals() {
    let out = Session::default()
        .execute_one(
            "select a,b,count(distinct a),sum(b)
         from (values (1,2),(1,2),(null,2),(1,null),(2,3)) t(a,b)
         where b=2 or b is null group by cube(a,b) order by all",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(2), BigInt(1), HugeInt(4)],
            vec![Int(1), Null, BigInt(1), HugeInt(4)],
            vec![Int(1), Null, BigInt(1), Null],
            vec![Null, Int(2), BigInt(0), HugeInt(2)],
            vec![Null, Int(2), BigInt(1), HugeInt(6)],
            vec![Null, Null, BigInt(0), HugeInt(2)],
            vec![Null, Null, BigInt(1), HugeInt(6)],
            vec![Null, Null, BigInt(1), Null],
        ]
    );
}

#[test]
fn duplicate_sets_have_independent_reductions() {
    let out = Session::default()
        .execute_one(
            "select coalesce(a,-1),count(distinct a),avg(a),arg_max(a,b)
         from (values(1,2),(1,3),(2,4)) t(a,b)
         group by grouping sets ((a),(),a) order by all",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(-1), BigInt(2), Real(4. / 3.), Int(2)],
            vec![Int(1), BigInt(1), Real(1.), Int(1)],
            vec![Int(1), BigInt(1), Real(1.), Int(1)],
            vec![Int(2), BigInt(1), Real(2.), Int(2)],
            vec![Int(2), BigInt(1), Real(2.), Int(2)],
        ]
    );
}

#[test]
fn only_empty_sets_survive_empty_input() {
    let out = Session::default()
        .execute_one(
            "select a,count(*),sum(a) from (values(1)) t(a)
         where false group by grouping sets ((),a,())",
        )
        .unwrap();
    assert_eq!(out.rows, vec![vec![Null, BigInt(0), Null]; 2]);
}

#[test]
fn many_identical_sets_do_not_recurse() {
    let sets = vec!["(a)"; 5000].join(",");
    let out = Session::default()
        .execute_one(&format!(
            "select count(*) from (select count(*) from (select 1 a) t
         group by grouping sets ({sets})) q"
        ))
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(5000)]]);
}

#[test]
fn grouping_validates_all_keys_before_execution() {
    let mut db = Session::default();
    for sql in [
        "select count(*) group by cube()",
        "select count(*) group by grouping sets ()",
        "select b from (values(1,2)) t(a,b) where false group by cube(a)",
        "select a from (values(1)) t(a) group by grouping sets ((a),(bogus))",
        "select count(*) from (values(1)) t(a) group by cube(a,a,a,a,a,a,a,a,a,a,a,a,a,a,a,a)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn hashed_distinct_inputs_are_counted_again_in_each_set() {
    let out = Session::default()
        .execute_one(
            "select count(distinct i) from (values (null,1),(101,1),(101,1),(202,1)) t(i,a)
         group by cube(a,a,a)",
        )
        .unwrap();
    assert_eq!(out.rows, vec![vec![BigInt(2)]; 8]);
}

#[test]
fn ordinal_tuple_uses_filtered_keys_and_original_aggregate_inputs() {
    let out = Session::default()
        .execute_one(
            "select a%2 as parity, sum(a), b+1, count(distinct a)
         from (values(1,2),(3,2),(1,3),(2,2),(null,2),(null,2),(7,0)) t(a,b)
         where b>0 group by 3,1,3 order by 1,3",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(0), HugeInt(2), Int(3), BigInt(1)],
            vec![Int(1), HugeInt(4), Int(3), BigInt(2)],
            vec![Int(1), HugeInt(1), Int(4), BigInt(1)],
            vec![Null, Null, Int(3), BigInt(0)],
        ]
    );
}

#[test]
fn ordinals_count_expanded_stars_and_mix_with_columns() {
    let out = Session::default()
        .execute_one(
            "select t.*, count(*), a+b from (values(1,2),(1,2),(1,3)) t(a,b)
         group by a,2,4 order by 2",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(2), BigInt(2), Int(3)],
            vec![Int(1), Int(3), BigInt(1), Int(4)],
        ]
    );
}

#[test]
fn computed_ordinal_runs_only_on_selected_rows() {
    let out = Session::default()
        .execute_one(
            "select abs(i),sum(i) from (values(-2147483648),(-2),(2)) t(i)
         where i > -3 group by 1",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(2), HugeInt(0)]]);
}

#[test]
fn invalid_positions_and_ungrouped_operands_fail_on_empty_input() {
    for sql in [
        "select i from range(0) t(i) group by 0",
        "select i from range(0) t(i) group by 2",
        "select i from range(0) t(i) group by 18446744073709551617",
        "select i,count(*) from range(0) t(i) group by 1,2",
        "select row_number() over () from range(0) t(i) group by 1",
        "select i+1,i from range(0) t(i) group by 1",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn computed_positions_use_bound_double_inputs_before_division() {
    let out = Session::default()
        .execute_one("select x,x//2,count(*) from (values(3),(3::double)) t(x) group by 1,2")
        .unwrap();
    assert_eq!(out.rows, [vec![Real(3.0), Real(1.5), BigInt(2)]]);
}

#[test]
fn empty_sets_keep_scalar_inputs_live_on_filtered_rows() {
    let mut db = Session::default();
    for grouping in ["grouping sets (())", "cube(i)"] {
        let out = db
            .execute_one(&format!(
                "select (select 7), count(*) from (values(1)) t(i) where false group by {grouping}"
            ))
            .unwrap();
        assert_eq!(out.rows, [vec![Int(7), BigInt(0)]]);
    }
}

#[test]
fn exists_offset_keeps_scalar_inputs_of_ordinal_keys() {
    let out = Session::default()
        .execute_one("select exists(select i+(select 1) from range(2) t(i) group by 1 offset 1)")
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true)]]);
}

#[test]
fn cube_reuses_volatile_aggregate_inputs_after_filtering() {
    let mut db = Session::default();
    db.execute("set threads=1; select setseed(0.42)").unwrap();
    let out = db.execute_one(
        "select i,sum(random()) from (values(1),(2)) t(i) where i=2 group by cube(i) order by i"
    ).unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(2), Real(0.747204143391125)],
            vec![Null, Real(0.747204143391125)],
        ]
    );
}

#[test]
fn volatile_aggregate_filters_short_circuit_before_materialization() {
    let out = Session::default()
        .execute_one(
            "select i,first(i) filter(where true or (random()>0 and cast(v as int)>1))
         from (values(1,'bad')) t(i,v) group by cube(i) order by all",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1), Int(1)], vec![Null, Int(1)]]);
}

#[test]
fn ordinal_keys_reserve_seeded_streams_before_aggregate_inputs() {
    let mut db = Session::default();
    db.execute("set threads=1; select setseed(0.42)").unwrap();
    let out = db
        .execute_one("select random() as x, sum(random()) from range(2) group by 1,1 order by 1")
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Real(0.6736244023239688), Real(0.329703331670152)],
            vec![Real(0.747204143391125), Real(0.44176862017860546)],
        ]
    );
}

#[test]
fn cube_skips_volatile_denominator_weights_for_null_measures() {
    let mut db = Session::default();
    db.execute("set threads=1; select setseed(0.42)").unwrap();
    let out = db
        .execute_one(
            "select i,weighted_avg(v,random()) from (values(1,null),(1,2),(1,4)) t(i,v)
         group by cube(i) order by all",
        )
        .unwrap();
    let average = Real(4.87753063363506);
    assert_eq!(
        out.rows,
        [vec![Int(1), average.clone()], vec![Null, average]]
    );
}

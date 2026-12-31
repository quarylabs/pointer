use pointer::{Session, Value::*};

#[test]
fn states_keep_their_signature_through_storage_and_nested_combinations() {
    let mut db = Session::default();
    db.execute_one(
        "create table states as
         select product(v) export_state as p, bool_and(b) export_state as a,
                bool_or(b) export_state as o
         from (values (1,2,true), (2,null,null), (1,3,false), (3,-4,true)) t(k,v,b)
         group by k",
    )
    .unwrap();
    let sql = "select finalize(combine_aggr(p)),
                      finalize(combine_aggr(a)), finalize(combine_aggr(o)),
                      finalize(combine(combine_aggr(p),product(2) export_state))
               from states";
    let expected = vec![Real(-24.0), Bool(false), Bool(true), Real(-192.0)];
    assert_eq!(
        db.execute_one(sql).unwrap().rows,
        std::slice::from_ref(&expected)
    );
    assert!(
        db.execute_one("insert into states select p,o,a from states")
            .is_err()
    );
    assert!(
        db.execute_one("insert into states(a) select bool_or(null) export_state")
            .is_err()
    );
    assert_eq!(db.execute_one(sql).unwrap().rows, [expected]);
}

#[test]
fn empty_and_all_null_states_are_typed_identities() {
    let mut db = Session::default();
    for filter in ["", "where false"] {
        let sql = format!(
            "select finalize(p), finalize(combine(a,a)),
                    finalize(combine(o,o))
             from (select product(null) export_state as p, bool_and(null) export_state as a,
                          bool_or(null) export_state as o {filter}) t"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Null, Null, Null]]);
    }
    assert_eq!(
        db.execute_one(
            "select finalize(combine(product(null) export_state, product(3) export_state)),
                    finalize(combine(bool_and(false) export_state, bool_and(null) export_state)),
                    finalize(combine(bool_or(null) export_state, bool_or(true) export_state))"
        )
        .unwrap()
        .rows,
        [vec![Real(3.0), Bool(false), Bool(true)]]
    );
    assert_eq!(
        db.execute_one(
            "select finalize(combine_aggr(s)) from
             (select product(2) export_state as s) t where false"
        )
        .unwrap()
        .rows,
        [vec![Null]]
    );
}

#[test]
fn signatures_are_checked_before_evaluation() {
    let mut db = Session::default();
    for sql in [
        "select combine(bool_and(null) export_state, bool_or(null) export_state) where false",
        "select combine(product(2) export_state, bool_and(true) export_state)",
        "select product(null) export_state union all select bool_or(null) export_state",
        "select combine(product(2) export_state, null)",
        "select combine(null, bool_and(true) export_state)",
        "select finalize(null)",
        "select finalize(product(2))",
        "select combine_aggr(true)",
        "select product(distinct 2) export_state",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn union_preserves_state_signatures_when_widening_to_the_accumulator() {
    let mut db = Session::default();
    for (input, expected) in [
        (
            "select 2::tinyint as s union all select product(3) export_state",
            Real(6.0),
        ),
        (
            "select product(3) export_state as s union all select 2::smallint",
            Real(6.0),
        ),
        (
            "select product(3) export_state as s union all select 2",
            Real(6.0),
        ),
        (
            "select 2 as s union all select product(3) export_state",
            Real(6.0),
        ),
        (
            "select bool_and(true) export_state as s union all select false",
            Bool(false),
        ),
        (
            "select bool_or(false) export_state as s union all select bool_or(true) export_state",
            Bool(true),
        ),
    ] {
        let sql = format!("select finalize(combine_aggr(s)) from ({input}) t");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![expected]]);
    }
    assert!(db.execute_one("select finalize(s) from (select false as s union all select bool_or(true) export_state) t").is_err());
}

#[test]
fn ordered_pages_compare_stored_accumulators() {
    let mut db = Session::default();
    db.execute_one("create table states as select product(3) export_state as p, bool_and(true) export_state as b union all select product(2) export_state, bool_and(false) export_state").unwrap();
    for sql in [
        "select * from states order by p limit 1",
        "select p, b from states order by b limit 1",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap().rows,
            [vec![Real(2.0), Bool(false)]]
        );
    }
}

#[test]
fn returning_exposes_scalars_without_changing_stored_signatures() {
    let mut db = Session::default();
    db.execute_one("create table states as select product(3) export_state as p")
        .unwrap();
    assert_eq!(
        db.execute_one("insert into states select product(2) export_state returning p")
            .unwrap()
            .rows,
        [vec![Real(2.0)]]
    );
    let out = db
        .execute("select finalize(combine_aggr(p)) from states; delete from states returning *")
        .unwrap();
    assert_eq!(out[0].rows, [vec![Real(6.0)]]);
    assert_eq!(out[1].rows, [vec![Real(3.0)], vec![Real(2.0)]]);
}

#[test]
fn scalar_states_bind_alongside_computed_aggregate_slots() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select count(*), finalize(combine((select product(2) export_state),
                                          product(v) export_state))
         from (values (2),(3)) t(v)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![BigInt(2), Real(12.0)]]);
}

#[test]
fn seeded_streams_inside_state_expressions_advance_per_row() {
    let mut db = Session::default();
    db.execute("set threads=1; select setseed(0.42)").unwrap();
    let result = db
        .execute_one(
            "select finalize(combine(s, case when random() < 0.7 then s else t end))
         from (select product(2) export_state s, product(3) export_state t) a, range(3)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Real(6.0)], vec![Real(4.0)], vec![Real(4.0)]]
    );
}

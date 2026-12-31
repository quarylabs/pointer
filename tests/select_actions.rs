use pointer::{
    Session,
    Value::{Int, Null},
};

#[test]
fn both_phases_run_once_even_for_empty_source() {
    let mut db = Session::default();
    db.execute("create table t(x int); insert into t values(7);
        create table l(phase int,n int);
        create trigger b before insert on t for each statement insert into l select 0,count(*) from t;
        create trigger a after insert on t insert into l select 1,count(*) from t;
        insert into t values(2),(2),(null);
        insert into t select 3 where false").unwrap();
    assert_eq!(
        db.execute_one("select * from l").unwrap().rows,
        [
            vec![Int(0), Int(1)],
            vec![Int(1), Int(4)],
            vec![Int(0), Int(4)],
            vec![Int(1), Int(4)]
        ]
    );
}

#[test]
fn before_writes_are_visible_to_the_insert_source() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); create table l(x int);
        create trigger b before insert on t insert into l select 3;
        insert into t select x from l",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(3)]]
    );
}

#[test]
fn new_is_per_row_but_count_sees_the_whole_batch() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); insert into t values(7);
        create table l(x int,n int);
        create trigger a after insert on t for each row insert into l select new.x,count(*) from t;
        insert into t values(2),(2),(null);
        insert into t select 3 where false",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from l order by x").unwrap().rows,
        [
            vec![Int(2), Int(4)],
            vec![Int(2), Int(4)],
            vec![Null, Int(4)]
        ]
    );
}

#[test]
fn failed_select_action_discards_target_and_earlier_action() {
    for phase in ["before", "after"] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(x int); insert into t values(7);
            create table l(x int); create table u(x int unique); insert into u values(7);
            create trigger a {phase} insert on t insert into l select x from t;
            create trigger z {phase} insert on t insert into u select x from t"
        ))
        .unwrap();
        let err = db.execute_one("insert into t values(2),(3)").unwrap_err();
        assert!(err.contains("Constraint Error"));
        for table in ["t", "u"] {
            assert_eq!(
                db.execute_one(&format!("select * from {table}"))
                    .unwrap()
                    .rows,
                [vec![Int(7)]]
            );
        }
        assert!(db.execute_one("select * from l").unwrap().rows.is_empty());
    }
}

#[test]
fn creation_binds_without_writing() {
    let mut db = Session::default();
    db.execute("create table t(x int); create table l(x int)")
        .unwrap();
    for body in ["select bad from t", "select 1,2", "select * from missing"] {
        assert!(
            db.execute_one(&format!(
                "create trigger a after insert on t insert into l {body}"
            ))
            .is_err()
        );
    }
    db.execute_one("create trigger a after insert on t insert into l select 1")
        .unwrap();
    assert!(db.execute_one("select * from l").unwrap().rows.is_empty());
}

#[test]
fn nested_before_precedes_action_scan_and_failure_discards_every_write() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); create table l(x int unique); create table s(x int);
        create trigger b before insert on l insert into s values(42);
        create trigger a after insert on t insert into l select x from s;
        insert into t values(1)",
    )
    .unwrap();
    assert!(db.execute_one("insert into t values(2)").is_err());
    for name in ["l", "s"] {
        assert_eq!(
            db.execute_one(&format!("select x from {name}"))
                .unwrap()
                .rows,
            [vec![Int(42)]]
        );
    }
    assert_eq!(
        db.execute_one("select x from t").unwrap().rows,
        [vec![Int(1)]]
    );
}

#[test]
fn alphabetical_actions_see_preceding_writes_and_preserve_empty_row_batch() {
    let mut db = Session::default();
    db.execute("create table t(x int); create table l(x int); create table s(x int); create table u(x int);
        create trigger z after insert on l insert into u select x from s;
        create trigger a after insert on l insert into s select count(*) from l;
        create trigger r after insert on t for each row insert into l select new.x + 1 where new.x > 0;
        insert into t values(1),(1),(null);
        insert into t select 3 where false").unwrap();
    assert_eq!(
        db.execute_one("select * from l").unwrap().rows,
        [vec![Int(2)], vec![Int(2)]]
    );
    assert_eq!(
        db.execute_one("select * from u").unwrap().rows,
        [vec![Int(2)], vec![Int(2)], vec![Int(2)]]
    );
}

#[test]
fn derived_new_projection_preserves_column_name() {
    let mut db = Session::default();
    db.execute("create table t(x int); create table l(y int);
        create trigger a after insert on t for each row insert into l select x from (select new.x) q;
        insert into t values(42),(null)").unwrap();
    assert_eq!(
        db.execute_one("select y from l").unwrap().rows,
        [vec![Int(42)], vec![Null]]
    );
}

#[test]
fn limited_trigger_sorts_use_firing_session_even_when_nested() {
    let mut db = Session::default();
    db.execute("create table t(x int); create table l(x int); create table s(x int);
        create table z(x int); insert into s values(7),(null);
        create trigger a after insert on t insert into l select x from s order by x limit 1;
        create trigger b after insert on l insert into z select x from s order by x desc limit 1;
        create trigger c after insert on l insert into z select x from s order by x nulls last limit 1").unwrap();
    let mut peer = db.connect();
    peer.execute("set default_null_order=nulls_first; insert into t values(1)")
        .unwrap();
    db.execute_one("insert into t values(2)").unwrap();
    peer.execute("reset default_null_order; insert into t values(3)")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from l").unwrap().rows,
        [vec![Null], vec![Int(7)], vec![Int(7)]]
    );
    assert_eq!(
        db.execute_one("select * from z").unwrap().rows,
        [
            vec![Null],
            vec![Int(7)],
            vec![Int(7)],
            vec![Int(7)],
            vec![Int(7)],
            vec![Int(7)]
        ]
    );
}

#[test]
fn negating_minimum_new_field_aborts_the_batch() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); create table l(y bigint);
         create trigger a after insert on t for each row insert into l select -new.x",
    )
    .unwrap();
    let error = db
        .execute_one("insert into t values(1),(-2147483648)")
        .unwrap_err();
    assert!(error.contains("integer overflow"), "{error}");
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
    assert!(db.execute_one("select * from l").unwrap().rows.is_empty());
}

#[test]
fn new_field_does_not_require_unused_first_rank_sort_key() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); create table l(y int, z bigint);
         create trigger a after insert on t for each row insert into l
         select new.x, row_number() over(order by i) r
         from (select 'bad'::int i) q qualify r=1;
         insert into t values(1),(2)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select y from l where z=1 order by y")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(2)]]
    );
}

#[test]
fn computed_rows_precede_triggered_appends_but_do_not_fire_again() {
    let mut db = Session::default();
    db.execute(
        "create table s as select i from range(2) r(i);
         create table t(v varchar);
         create table l(v varchar);
         insert into t select concat('old', i) from s;
         insert into l select concat('log', i) from s;
         create trigger a after insert on t for each row insert into l values(new.v);
         insert into t select concat('new', i) from s",
    )
    .unwrap();
    for (table, prefix) in [("t", "old"), ("l", "log")] {
        let rows = db
            .execute_one(&format!("select * from {table}"))
            .unwrap()
            .rows;
        assert_eq!(
            rows,
            [
                format!("{prefix}0"),
                format!("{prefix}1"),
                "new0".into(),
                "new1".into()
            ]
            .map(|v| vec![pointer::Value::Text(v)])
        );
    }
}

#[test]
fn trigger_division_uses_definition_mode() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); create table l(x double);
         create trigger a after insert on t for each row insert into l select new.x/2;
         set integer_division=true;
         create trigger b after insert on t for each row insert into l select new.x/2;
         reset integer_division;
         insert into t values(3)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from l order by x").unwrap().rows,
        [
            vec![pointer::Value::Real(1.0)],
            vec![pointer::Value::Real(1.5)]
        ]
    );
}

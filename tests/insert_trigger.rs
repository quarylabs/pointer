use pointer::{Session, Value};

fn count(db: &mut Session, table: &str) -> Value {
    db.execute_one(&format!("select count(*) from {table}"))
        .unwrap()
        .rows[0][0]
        .clone()
}

#[test]
fn row_actions_preserve_duplicates_and_batch_nested_statement_actions() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int, y int); create table u(x int);
        create table log(n int);
        create trigger b before insert on u for each statement insert into log values (1);
        create trigger r after insert on t for each row insert into u values (new.x);
        insert into t(y,x) values(1,'3'),(2,3),(3,null)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from u").unwrap().rows,
        [vec![Value::Int(3)], vec![Value::Int(3)], vec![Value::Null]]
    );
    assert_eq!(count(&mut db, "log"), Value::BigInt(1));
}

#[test]
fn actions_and_trigger_ddl_follow_transactions() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); create table l(x int);
        begin; create trigger a after insert on t insert into l values(1);
        insert into t values(1),(2)",
    )
    .unwrap();
    assert_eq!(count(&mut db, "l"), Value::BigInt(1));
    db.execute("rollback; insert into t values(3)").unwrap();
    assert_eq!(count(&mut db, "l"), Value::BigInt(0));
    db.execute(
        "begin; create trigger a after insert on t insert into l values(1);
        commit; begin; insert into t values(4); rollback",
    )
    .unwrap();
    assert_eq!(count(&mut db, "t"), Value::BigInt(1));
    assert_eq!(count(&mut db, "l"), Value::BigInt(0));
    let mut peer = db.connect();
    peer.execute_one("insert into t select 1 where false")
        .unwrap();
    assert_eq!(count(&mut db, "l"), Value::BigInt(1));
}

#[test]
fn failed_action_discards_target_and_prior_actions() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); create table l(x int unique);
        create table b(x int); create trigger a_first after insert on t for each row insert into b values(new.x);
        create trigger post after insert on t for each row insert into l values(new.x)",
    )
    .unwrap();
    for tx in [false, true] {
        if tx {
            db.execute("begin; insert into t values(1)").unwrap();
        }
        assert!(
            db.execute_one("insert into t values(2),(2)")
                .unwrap_err()
                .contains("Constraint Error")
        );
        if tx {
            db.execute_one("rollback").unwrap();
        }
        for table in ["t", "b", "l"] {
            assert_eq!(count(&mut db, table), Value::BigInt(0));
        }
    }
}

#[test]
fn mixed_granularity_is_rejected_at_creation() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); create table l(x int);
        create trigger a after insert on t insert into l values(1)",
    )
    .unwrap();
    assert!(
        db.execute_one(
            "create trigger r after insert on t for each row insert into l values(new.x)"
        )
        .is_err()
    );
    db.execute_one("insert into t values(1),(2)").unwrap();
    assert_eq!(count(&mut db, "l"), Value::BigInt(1));
}

#[test]
fn unsupported_definitions_and_upserts_cannot_bypass_actions() {
    let mut db = Session::default();
    db.execute("create table t(x int primary key); create table l(x int)")
        .unwrap();
    for definition in [
        "before insert on t for each row insert into l values(new.x)",
        "after update on t insert into l values(1)",
        "after insert on t insert into l select new.x",
        "after insert on t for each row insert into l select 1",
        "after insert on t for each row insert into l select new.y",
        "after insert on t for each row insert into l select new.x from t as new",
        "after insert on t insert into l values(1),(2)",
        "after insert on t insert into l select $x",
        "after insert on t insert into t values(1)",
    ] {
        assert!(
            db.execute_one(&format!("create trigger a {definition}"))
                .is_err(),
            "{definition}"
        );
    }
    db.execute_one("create trigger a after insert on t insert into l values(1)")
        .unwrap();
    assert!(
        db.execute_one("create trigger b after insert on l insert into t values(2)")
            .is_err()
    );
    assert!(
        db.execute_one("insert into t values(2) on conflict do nothing")
            .is_err()
    );
    assert_eq!(count(&mut db, "t"), Value::BigInt(0));
    assert_eq!(count(&mut db, "l"), Value::BigInt(0));
    let out = db
        .execute_one("insert into t values(2),(3) returning x")
        .unwrap();
    assert_eq!(out.rows, [vec![Value::Int(2)], vec![Value::Int(3)]]);
    assert_eq!(count(&mut db, "l"), Value::BigInt(1));
}

#[test]
fn protect_read_and_write_dependencies_even_with_buffered_appends() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int); create table l(x int); create table s(x int,y int);
        insert into s values(1,2);
        create trigger a after insert on t insert into l select x from (select x from s) as q",
    )
    .unwrap();
    for ddl in [
        "drop table l",
        "alter table s rename to other",
        "alter table t add y int",
        "alter table l rename x to y",
    ] {
        assert!(db.execute_one(ddl).is_err(), "{ddl}");
    }
    db.execute("begin; insert into s values(2,3)").unwrap();
    assert!(db.execute_one("alter table s drop column x").is_err());
    db.execute("rollback; insert into t values(5)").unwrap();
    assert_eq!(
        db.execute_one("select * from l").unwrap().rows,
        [vec![Value::Int(1)]]
    );
    db.execute("drop table t; drop table s; drop table l")
        .unwrap();
}

#[test]
fn commit_rejects_stale_dependencies_in_either_order() {
    for trigger_first in [true, false] {
        let mut db = Session::default();
        db.execute("create table t(x int); create table l(x int); create table s(x int)")
            .unwrap();
        let mut peer = db.connect();
        db.execute("begin; create trigger a after insert on t insert into l select x from s")
            .unwrap();
        peer.execute("begin; drop table s; create table s(x int); insert into s values(7)")
            .unwrap();
        let (first, second) = if trigger_first {
            (&mut db, &mut peer)
        } else {
            (&mut peer, &mut db)
        };
        first.execute_one("commit").unwrap();
        assert!(
            second
                .execute_one("commit")
                .unwrap_err()
                .contains("conflict")
        );
        db.execute("insert into s values(1); insert into t values(2)")
            .unwrap();
        assert_eq!(count(&mut db, "l"), Value::BigInt(i64::from(trigger_first)));
    }
}

#[test]
fn concurrent_ddl_cannot_publish_a_cycle_or_silently_miss_an_action() {
    let mut db = Session::default();
    db.execute("create table t(x int); create table l(x int)")
        .unwrap();
    let mut peer = db.connect();
    let mut writer = db.connect();
    writer.execute("begin; insert into t values(1)").unwrap();
    peer.execute("begin; create trigger b after insert on l insert into t values(2)")
        .unwrap();
    db.execute_one("create trigger a after insert on t insert into l values(3)")
        .unwrap();
    assert!(peer.execute_one("commit").is_err());
    assert!(writer.execute_one("commit").is_err());
    assert_eq!(count(&mut db, "t"), Value::BigInt(0));
    db.execute("begin; insert into t values(4)").unwrap();
    assert_eq!(count(&mut peer, "l"), Value::BigInt(0));
    db.execute_one("commit").unwrap();
    assert_eq!(count(&mut peer, "l"), Value::BigInt(1));
    assert_eq!(count(&mut peer, "t"), Value::BigInt(1));
}

use pointer::{Session, Value};

fn rows(db: &mut Session) -> Vec<Vec<Value>> {
    db.execute_one("select * from t").unwrap().rows
}

#[test]
fn snapshots_include_catalog_and_are_refreshed_only_after_transaction_end() {
    let mut a = Session::default();
    a.execute(
        "create table t(i int); insert into t values (1); begin transaction;
               alter table t add j int default 3; insert into t(i) values (2)",
    )
    .unwrap();
    let mut b = a.connect();
    b.execute_one("begin").unwrap();
    assert_eq!(rows(&mut b), [vec![Value::Int(1)]]);
    a.execute_one("commit transaction").unwrap();
    assert_eq!(rows(&mut b), [vec![Value::Int(1)]]);
    b.execute_one("commit").unwrap();
    assert_eq!(
        rows(&mut b),
        [
            vec![Value::Int(1), Value::Int(3)],
            vec![Value::Int(2), Value::Int(3)]
        ]
    );
    b.execute("begin; alter table t rename to u; create table t(k int); rollback transaction")
        .unwrap();
    assert_eq!(rows(&mut b), rows(&mut a));
    assert!(b.execute_one("select * from u").is_err());
    assert!(Session::default().execute_one("select * from t").is_err());
}

#[test]
fn concurrent_changes_follow_row_identity_and_rebase_private_appends() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create table t as select range as i from range(3); begin")
        .unwrap();
    b.execute("begin; delete from t where i=0; insert into t values (4)")
        .unwrap();
    a.execute("update t set i=10 where i=1; insert into t values (5); commit")
        .unwrap();
    assert_eq!(
        rows(&mut b),
        [
            vec![Value::BigInt(1)],
            vec![Value::BigInt(2)],
            vec![Value::BigInt(4)]
        ]
    );
    b.execute_one("commit").unwrap();
    assert_eq!(rows(&mut a), [10, 2, 5, 4].map(|i| vec![Value::BigInt(i)]));
    a.execute("begin; delete from t where i=5").unwrap();
    b.execute("update t set i=9 where i=4").unwrap();
    a.execute_one("commit").unwrap();
    assert_eq!(rows(&mut b), [10, 2, 9].map(|i| vec![Value::BigInt(i)]));
}

#[test]
fn conflicts_never_publish_part_of_a_transaction() {
    for other in [
        "update t set i=1",
        "delete from t",
        "alter table t add x int",
        "drop table t",
        "drop table t; create table t(i int); insert into t values (1)",
    ] {
        let mut a = Session::default();
        let mut b = a.connect();
        a.execute(
            "create table t(i int); insert into t values (1);
                   create table guard(i int); begin; insert into guard values (3);
                   update t set i=2",
        )
        .unwrap();
        b.execute(other).unwrap();
        assert!(
            a.execute_one("commit").unwrap_err().contains("conflict"),
            "{other}"
        );
        assert!(
            b.execute_one("select * from guard")
                .unwrap()
                .rows
                .is_empty()
        );
        assert!(a.execute_one("rollback").is_err());
    }
}

#[test]
fn rollback_disconnect_and_aborted_commit_discard_only_private_changes() {
    let mut a = Session::default();
    a.execute("create table t(i int)").unwrap();
    for failure in ["begin", "select 'bad'::int", "invalid sql"] {
        let mut b = a.connect();
        b.execute("begin; insert into t values (42)").unwrap();
        assert!(b.execute_one(failure).is_err());
        assert!(b.execute_one("select 1").unwrap_err().contains("aborted"));
        b.execute_one("commit").unwrap();
        assert!(rows(&mut a).is_empty());
    }
    a.connect()
        .execute("begin; insert into t values (42)")
        .unwrap();
    assert!(rows(&mut a).is_empty());
    assert!(a.execute_one("commit").is_err());
    assert!(a.execute_one("begin; commit").is_err());
    assert!(a.execute_one("rollback").is_err());
}

#[test]
fn no_op_writes_do_not_conflict_with_schema_changes() {
    for local_no_op in [false, true] {
        let mut a = Session::default();
        let mut b = a.connect();
        a.execute("create table t(i int); begin; create table marker(i int)")
            .unwrap();
        let noop = "delete from t where i=0; update t set i=2; insert into t select * from t";
        if local_no_op {
            a.execute(noop).unwrap();
            b.execute_one("drop table t").unwrap();
        } else {
            a.execute_one("drop table t").unwrap();
            b.execute(noop).unwrap();
        }
        a.execute_one("commit").unwrap();
        b.execute_one("select * from marker").unwrap();
        assert!(b.execute_one("select * from t").is_err());
    }
}

#[test]
fn deleted_row_identity_is_not_reused_across_overlapping_snapshots() {
    let mut a = Session::default();
    let mut b = a.connect();
    let mut c = a.connect();
    a.execute("create table t(i int); begin; insert into t values (10)")
        .unwrap();
    b.execute_one("insert into t values (20)").unwrap();
    c.execute("begin; update t set i=30").unwrap();
    b.execute_one("delete from t").unwrap();
    a.execute_one("commit").unwrap();
    assert!(c.execute_one("commit").is_err());
    assert_eq!(rows(&mut b), [vec![Value::Int(10)]]);
}

fn share(db: &mut Session) -> String {
    db.execute("begin; set variable txid = share_transaction()")
        .unwrap();
    let Value::Text(id) = &db.execute_one("select getvariable('txid')").unwrap().rows[0][0] else {
        panic!("expected a string transaction identifier")
    };
    assert!(!id.is_empty());
    id.clone()
}

#[test]
fn shared_catalog_survives_creator_commit_until_last_vote() {
    let mut a = Session::default();
    let mut b = a.connect();
    let mut observer = a.connect();
    a.execute("create table t(i int)").unwrap();
    let id = share(&mut a);
    let join = format!("join transaction '{id}'");
    assert!(Session::default().execute_one(&join).is_err());
    b.execute_one(&join).unwrap();
    assert_eq!(
        b.execute_one("select share_transaction(), getvariable('txid')")
            .unwrap()
            .rows,
        [vec![Value::Text(id.clone()), Value::Null]]
    );
    a.execute("insert into t values (1)").unwrap();
    assert_eq!(rows(&mut b), [vec![Value::Int(1)]]);
    b.execute("create table u as select * from t").unwrap();
    assert_eq!(a.execute_one("select * from u").unwrap().rows, rows(&mut b));
    a.execute("commit").unwrap();
    assert!(rows(&mut a).is_empty());
    a.execute(&format!("{join}; insert into t values (2); commit"))
        .unwrap();
    assert!(rows(&mut observer).is_empty());
    b.execute("commit").unwrap();
    assert_eq!(
        rows(&mut observer),
        [vec![Value::Int(1)], vec![Value::Int(2)]]
    );
    assert!(
        observer
            .execute_one(&join)
            .unwrap_err()
            .contains("invalid transaction identifier")
    );
    assert_ne!(share(&mut a), id);
}

#[test]
fn rollback_and_disconnect_veto_publication_without_ending_other_participants() {
    for disconnect in [true, false] {
        let mut a = Session::default();
        a.execute("create table t(i int)").unwrap();
        let join = format!("join transaction '{}'", share(&mut a));
        let mut b = a.connect();
        b.execute(&format!("{join}; insert into t values(3)"))
            .unwrap();
        if disconnect {
            drop(b)
        } else {
            b.execute("rollback").unwrap();
        }
        let mut c = a.connect();
        c.execute_one(&join).unwrap();
        assert_eq!(rows(&mut c), [vec![Value::Int(3)]]);
        c.execute("commit").unwrap();
        assert!(
            a.execute_one("commit")
                .unwrap_err()
                .contains("sharing the transaction rolled it back")
        );
        assert!(rows(&mut a).is_empty());
        assert!(c.execute_one(&join).is_err());
    }
}

#[test]
fn sharing_requires_an_active_healthy_transaction_and_literal_identifier() {
    let mut a = Session::default();
    for sql in [
        "select share_transaction()",
        "join transaction ''",
        "join transaction 'unknown'",
        "join transaction 1",
        "join transaction (select 'id')",
        "join transaction 'x' 'y'",
    ] {
        assert!(a.execute_one(sql).is_err(), "{sql}");
    }
    let id = share(&mut a);
    let join = format!("join transaction $${id}$$");
    assert!(a.execute_one(&join).is_err());
    let mut b = a.connect();
    b.execute_one(&join).unwrap();
    assert!(b.execute_one("select * from missing").is_err());
    assert!(a.execute_one("select 1").unwrap_err().contains("aborted"));
    assert!(
        a.connect()
            .execute_one(&join)
            .unwrap_err()
            .contains("aborted")
    );
}

#[test]
fn concurrent_rejoins_append_once_and_survive_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute("create table t(i int)").unwrap();
    let join = format!("join transaction '{}'", share(&mut db));
    std::thread::scope(|scope| {
        for i in 0..8 {
            let mut worker = db.connect();
            let sql = format!("{join}; insert into t values ({i}); select * from t; commit");
            scope.spawn(move || {
                for _ in 0..10 {
                    worker.execute(&sql).unwrap();
                }
            });
        }
    });
    assert_eq!(rows(&mut db).len(), 80);
    assert!(rows(&mut db.connect()).is_empty());
    db.execute("commit").unwrap();
    let mut db = db.restart().unwrap();
    let data = rows(&mut db);
    for i in 0..8 {
        assert_eq!(
            data.iter().filter(|row| row[0] == Value::Int(i)).count(),
            10
        );
    }
    assert!(db.execute_one(&join).is_err());
}

#[test]
fn racing_final_commits_publish_exactly_once() {
    let mut owner = Session::default();
    owner.execute("create table t(i int)").unwrap();
    let join = format!("join transaction '{}'", share(&mut owner));
    let mut peer = owner.connect();
    let mut observer = owner.connect();
    peer.execute(&format!("{join}; insert into t values (1)"))
        .unwrap();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for mut participant in [owner, peer] {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                participant.execute_one("commit").unwrap();
            });
        }
    });
    assert_eq!(rows(&mut observer), [vec![Value::Int(1)]]);
    assert!(observer.execute_one(&join).is_err());
}

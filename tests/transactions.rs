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

#[test]
fn aggregate_prefix_tracks_snapshot_forks_and_non_append_changes() {
    let mut a = Session::default();
    a.execute("create table t(i int primary key, d double); insert into t values (1, 1.5)")
        .unwrap();
    let mut b = a.connect();
    let check = |db: &mut Session, n, total| {
        let got = db.execute_one("select count(i), sum(d) from t").unwrap();
        assert_eq!(got.rows, [vec![Value::BigInt(n), Value::Real(total)]]);
    };
    check(&mut a, 1, 1.5);
    a.execute("begin; insert into t values (2, 3)").unwrap();
    b.execute_one("insert into t values (3, 4)").unwrap();
    check(&mut a, 2, 4.5);
    check(&mut b, 2, 5.5);
    a.execute_one("commit").unwrap();
    check(&mut b, 3, 8.5);
    b.execute_one("update t set d=null where i=2").unwrap();
    check(&mut a, 3, 5.5);
    a.execute_one("delete from t where i=3").unwrap();
    check(&mut b, 2, 1.5);
    b.execute_one("insert into t values (1, 5) on conflict do update set d=excluded.d")
        .unwrap();
    check(&mut a, 2, 5.0);
    assert_eq!(
        a.execute_one("select count(d), sum(d) from t")
            .unwrap()
            .rows,
        [vec![Value::BigInt(1), Value::Real(5.0)]]
    );
}

#[test]
fn filtered_identity_limit_counts_survivors_without_reordering() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int, s varchar);
        insert into t values (1, null), (2, 'b'), (3, null), (4, 'a'), (5, 'z')",
    )
    .unwrap();
    let got = db
        .execute_one("select * from t where i is not null and s is not null limit 1 offset 1")
        .unwrap();
    assert_eq!(got.rows, [vec![Value::Int(4), Value::Text("a".into())]]);
    let got = db
        .execute_one("select * from t where s is not null order by s desc limit 1")
        .unwrap();
    assert_eq!(got.rows, [vec![Value::Int(5), Value::Text("z".into())]]);
}

#[test]
fn concurrent_readers_see_whole_committed_batches() {
    let mut db = Session::default();
    db.execute_one("create table t(i bigint, s varchar, d double, l int[], b boolean)")
        .unwrap();
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let mut conn = db.connect();
            std::thread::spawn(move || {
                for n in 1..=16 {
                    conn.execute_one(
                        "insert into t select
                            case when range % 3 = 0 then null else range end,
                            case when range % 5 = 0 then null else 'v' || range::varchar end,
                            case when range % 7 = 0 then null else range::double end,
                            case when range % 4 = 0 then null else [range] end,
                            range % 2 = 0 from range(37)",
                    )
                    .unwrap();
                    let got = conn
                        .execute_one(
                            "select count(i), count(s), count(d), count(l), count(b),
                                sum(i), max(s), sum(d), sum(len(l)) from t",
                        )
                        .unwrap();
                    let Value::BigInt(rows) = got.rows[0][4] else {
                        panic!()
                    };
                    let k = rows / 37;
                    assert!((n..=64).contains(&k));
                    assert_eq!(
                        got.rows[0],
                        [
                            Value::BigInt(24 * k),
                            Value::BigInt(29 * k),
                            Value::BigInt(31 * k),
                            Value::BigInt(27 * k),
                            Value::BigInt(37 * k),
                            Value::HugeInt(432 * i128::from(k)),
                            Value::Text("v9".into()),
                            Value::Real(561.0 * k as f64),
                            Value::HugeInt(27 * i128::from(k)),
                        ]
                    );
                    let visible = conn
                        .execute_one("select * from t where i is null and s is not null limit 5")
                        .unwrap();
                    let labels: Vec<_> =
                        visible.rows.iter().map(|row| row[1].to_string()).collect();
                    assert_eq!(labels, ["v3", "v6", "v9", "v12", "v18"]);
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(
        db.execute_one("select count(i), sum(d) from t")
            .unwrap()
            .rows,
        [vec![Value::BigInt(1536), Value::Real(35904.0)]]
    );
}

#[test]
fn buffered_edits_and_rollback_do_not_reuse_a_different_prefix() {
    let mut db = Session::default();
    db.execute("create table t(i int, d double); insert into t values (1, 2)")
        .unwrap();
    let mut reader = db.connect();
    let check = |db: &mut Session, n, total| {
        let got = db.execute_one("select count(*), sum(d) from t").unwrap();
        assert_eq!(got.rows, [vec![Value::BigInt(n), Value::Real(total)]]);
    };
    check(&mut db, 1, 2.0);
    db.execute("begin; insert into t values (2, 3); update t set d=7 where i=1")
        .unwrap();
    check(&mut db, 2, 10.0);
    check(&mut reader, 1, 2.0);
    db.execute_one("rollback").unwrap();
    check(&mut db, 1, 2.0);
    db.execute("begin; update t set d=4 where i=1").unwrap();
    reader.execute_one("insert into t values (3, 5)").unwrap();
    check(&mut reader, 2, 7.0);
    check(&mut db, 1, 4.0);
    db.execute_one("commit").unwrap();
    check(&mut reader, 2, 9.0);
    assert_eq!(
        db.execute_one("select count(*), sum(d) from t where i=1")
            .unwrap()
            .rows,
        [vec![Value::BigInt(1), Value::Real(4.0)]]
    );
}

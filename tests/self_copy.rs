use pointer::{Session, Value::*};

#[test]
fn only_a_shadowing_cte_prevents_self_copy() {
    let mut db = Session::default();
    db.execute("create table t as select 1 i; insert into t with t as (select 42) select * from t")
        .unwrap();
    for _ in 0..19 {
        db.execute_one("insert into t select * from t").unwrap();
    }
    db.execute_one("insert into t with unused as (select 9) select * from t")
        .unwrap();
    assert_eq!(
        db.execute_one("select count(*), max(i) from t")
            .unwrap()
            .rows,
        [vec![BigInt(2_097_152), Int(42)]]
    );
}

#[test]
fn self_copy_uses_statement_snapshot_and_real_rows() {
    let mut a = Session::default();
    a.execute("create table t(i int, s varchar default 'd'); insert into t values (1,'λ'),(2,null); begin").unwrap();
    let mut b = a.connect();
    let original = b.execute_one("select * from t").unwrap().rows;
    let count = a.execute_one("insert into t select * from t src").unwrap();
    assert_eq!(count.rows, [vec![BigInt(2)]]);
    assert_eq!(b.execute_one("select * from t").unwrap().rows, original);
    b.execute_one("insert into t(i) values (3)").unwrap();
    assert_eq!(
        a.execute_one("select * from t").unwrap().rows,
        [original.clone(), original.clone()].concat()
    );
    a.execute_one("commit").unwrap();
    let mut expected = original.clone();
    expected.push(vec![Int(3), Text("d".into())]);
    expected.extend(original);
    assert_eq!(b.execute_one("select * from t").unwrap().rows, expected);
    a.execute("begin; insert into t select * from t; update t set i=i+10; rollback")
        .unwrap();
    assert_eq!(a.execute_one("select * from t").unwrap().rows, expected);
    a.execute("begin; insert into t select * from t; commit; insert into t(i) values (4)")
        .unwrap();
    let mut published = [expected.clone(), expected.clone()].concat();
    published.push(vec![Int(4), Text("d".into())]);
    assert_eq!(b.execute_one("select * from t").unwrap().rows, published);
}

#[test]
fn ordinary_large_rows_become_a_restartable_period() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(i int);
        insert into t select * from range(1000000);
        insert into t values (null)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute("begin; insert into t select * from t; rollback")
        .unwrap();
    // Ordinary oversized scans are still bounded after rollback.
    assert!(db.execute_one("select * from t").is_err());
    db.execute("begin; insert into t select * from t; commit")
        .unwrap();
    let mut db = db.restart().unwrap();
    let summary = "select count(*), count(i), sum(i), min(i), max(i), avg(i) from t";
    let expected = vec![
        BigInt(2_000_002),
        BigInt(2_000_000),
        HugeInt(999_999_000_000),
        Int(0),
        Int(999_999),
        Real(499999.5),
    ];
    assert_eq!(
        db.execute_one(summary).unwrap().rows,
        std::slice::from_ref(&expected)
    );
    db.execute_one("begin").unwrap();
    assert_eq!(
        db.execute_one("insert into t select * from t")
            .unwrap()
            .rows,
        [vec![BigInt(2_000_002)]]
    );
    assert_eq!(
        db.execute_one("select count(*), sum(i) from t")
            .unwrap()
            .rows,
        [vec![BigInt(4_000_004), HugeInt(1_999_998_000_000)]]
    );
    assert_eq!(
        db.execute_one("select * from t limit 3 offset 3000001")
            .unwrap()
            .rows,
        [vec![Int(999999)], vec![Null], vec![Int(0)]]
    );
    db.execute_one("rollback").unwrap();
    assert_eq!(db.execute_one(summary).unwrap().rows, [expected]);
    db.execute_one("insert into t select * from t").unwrap();
    for sql in [
        "insert into t select * from t",
        "select * from t",
        "select sum(i+1) from t",
        "select count(distinct i) from t",
        "select count(*) from t where i=0",
        "select count(*) from t group by i",
        "select count(*) from t,t x",
        "insert into t select * from t where i=1",
        "insert into t select * from t returning *",
    ] {
        let error = db.execute_one(sql).unwrap_err();
        assert!(
            error.to_string().contains("cross product limit"),
            "{sql}: {error}"
        );
    }
    assert_eq!(
        db.execute_one("select count(*) from t").unwrap().rows,
        [vec![BigInt(4_000_004)]]
    );
}

#[test]
fn constraints_and_non_identity_queries_still_bind() {
    let mut db = Session::default();
    db.execute("create table k(i int primary key); insert into k values (1),(2)")
        .unwrap();
    let error = db.execute_one("insert into k select * from k").unwrap_err();
    assert!(error.to_string().contains("constraint"), "{error}");
    assert_eq!(
        db.execute_one("select count(*) from k").unwrap().rows,
        [vec![BigInt(2)]]
    );
    db.execute("create table t(i int); insert into t values (1),(2); insert into t select * from t; insert into t select * from t order by i desc limit 1").unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [1, 2, 1, 2, 2].map(|n| vec![Int(n)])
    );
    assert!(
        db.execute_one("insert into t select * from t a(x,y)")
            .is_err()
    );
    assert!(db.execute_one("alter table t add primary key(i)").is_err());
    assert_eq!(
        db.execute_one("select count(*) from t").unwrap().rows,
        [vec![BigInt(5)]]
    );
}

#[test]
fn filtered_double_sum_visits_matching_rows_only() {
    let mut db = Session::default();
    db.execute(
        "create table t(i double); insert into t values (1),(2); insert into t select * from t",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select sum(i) filter(where i>1) from t")
            .unwrap()
            .rows,
        [vec![Real(4.0)]]
    );
    for _ in 0..18 {
        db.execute_one("insert into t select * from t").unwrap();
    }
    assert_eq!(
        db.execute_one("select sum(i) filter(where i>1), sum(i) filter(where true) from t")
            .unwrap()
            .rows,
        [vec![Real(1_048_576.0), Real(1_572_864.0)]]
    );
}

#[test]
fn sums_keep_logical_order_across_periods() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(x double,y double,z double);
        insert into t values (1e16,1e16,null),(-1e16,1,null),(1,-1e16,null),(null,null,null)",
    )
    .unwrap();
    for _ in 0..18 {
        db.execute_one("insert into t select * from t").unwrap();
    }
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("select sum(y),count(*),sum(x),sum(z) from t")
            .unwrap()
            .rows,
        [vec![Real(0.0), BigInt(1_048_576), Real(1.0), Null]]
    );
}

#[test]
fn edits_after_reopen_affect_all_copies() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(i int, s varchar default 'd');
        insert into t values (1,'a'),(2,'b');
        insert into t select * from t",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute(
        "update t set i=10 where i=1; delete from t where i=2;
        insert into t(i) values (3)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("select * from t order by i").unwrap().rows,
        [
            vec![Int(3), Text("d".into())],
            vec![Int(10), Text("a".into())],
            vec![Int(10), Text("a".into())]
        ]
    );
}

#[test]
fn concurrent_copies_do_not_replay_against_a_newer_commit() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute("create table t(i int); insert into t values (1),(2)")
        .unwrap();
    let mut a = db.connect();
    let mut b = db.connect();
    for writer in [&mut a, &mut b] {
        writer
            .execute("begin; insert into t select * from t")
            .unwrap();
    }
    db.execute_one("update t set i=10 where i=1").unwrap();
    a.execute_one("commit").unwrap();
    b.execute_one("commit").unwrap();
    drop((a, b));
    assert_eq!(
        db.restart()
            .unwrap()
            .execute_one("select i from t order by i")
            .unwrap()
            .rows,
        [1, 1, 2, 2, 2, 10].map(|i| vec![Int(i)])
    );
}

#[test]
fn concurrent_doublings_keep_the_common_period() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (1)")
        .unwrap();
    for _ in 0..19 {
        db.execute_one("insert into t select * from t").unwrap();
    }
    let mut a = db.connect();
    let mut b = db.connect();
    for writer in [&mut a, &mut b] {
        writer
            .execute("begin; insert into t select * from t")
            .unwrap();
    }
    a.execute_one("commit").unwrap();
    b.execute_one("commit").unwrap();
    assert_eq!(
        db.execute_one("select count(*) from t").unwrap().rows,
        [vec![BigInt(3 * 524288)]]
    );
}

#[test]
fn unmatched_edits_preserve_repeated_counts() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (1)")
        .unwrap();
    for _ in 0..20 {
        db.execute_one("insert into t select * from t").unwrap();
    }
    for sql in [
        "delete from t where i=2",
        "update t set i=2 where i=3 returning i",
    ] {
        db.execute_one(sql).unwrap();
        assert_eq!(
            db.execute_one("select count(*) from t").unwrap().rows,
            [vec![BigInt(1048576)]]
        );
    }
}

#[test]
fn narrow_reads_bind_logical_rows_and_keep_ordered_ties() {
    let mut db = Session::default();
    db.execute("create table t(i int, j int, s varchar); insert into t values (2,1,'a'),(1,2,'b'),(1,3,'c'); insert into t select * from t").unwrap();
    assert_eq!(
        db.execute_one("select i,j from t order by i limit 3 offset 1")
            .unwrap()
            .rows,
        [
            vec![Int(1), Int(3)],
            vec![Int(1), Int(2)],
            vec![Int(1), Int(3)]
        ]
    );
    assert_eq!(
        db.execute_one("select count(*),sum(i+1) from t")
            .unwrap()
            .rows,
        [vec![BigInt(6), HugeInt(14)]]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn oversized_edit_releases_partial_page_before_reporting_error() {
    const WORKER: &str = "POINTER_CAPPED_SELF_COPY";
    if std::env::var_os(WORKER).is_none() {
        let output = std::process::Command::new("prlimit")
            .args(["--as=268435456", "--cpu=2", "--core=0", "--"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "oversized_edit_releases_partial_page_before_reporting_error",
                "--nocapture",
            ])
            .env("MALLOC_ARENA_MAX", "2")
            .env(WORKER, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }

    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (2)")
        .unwrap();
    for _ in 0..22 {
        db.execute_one("insert into t select * from t").unwrap();
    }
    db.execute_one("begin").unwrap();
    assert_eq!(
        db.execute_one("update t set i=3").unwrap_err(),
        "not enough memory for computed rows"
    );
    db.execute_one("rollback").unwrap();
    assert_eq!(
        db.execute_one("select count(*),sum(i) from t")
            .unwrap()
            .rows,
        [vec![BigInt(4_194_304), HugeInt(8_388_608)]]
    );
}

#[test]
fn ordered_exists_reduces_only_live_period_slots() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (2)")
        .unwrap();
    for _ in 0..20 {
        db.execute_one("insert into t select * from t").unwrap();
    }
    assert_eq!(
        db.execute_one(
            "select exists(select count(*),sum(i) from t order by 2),
        exists(select sum(cast('bad' as int)), count(*) as n from t order by n)"
        )
        .unwrap()
        .rows,
        [vec![Bool(true), Bool(true)]]
    );
}

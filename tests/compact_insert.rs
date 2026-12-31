use pointer::{Session, Value::*};

#[test]
fn pages_and_checkpoints_span_stored_and_computed_rows() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table src as select i, concat('old', i) as v from range(10000) tbl(i);
         create table dst as select * from src",
    )
    .unwrap();
    let result = db
        .execute_one("insert into dst select s.i - 1, concat('π', s.i - 1) from src s")
        .unwrap();
    assert_eq!(result.names, ["Count"]);
    assert_eq!(result.rows, [vec![BigInt(10000)]]);
    db.execute("update src set i=42 where i=0; drop table src")
        .unwrap();
    let expected = [
        vec![BigInt(9999), Text("old9999".into())],
        vec![BigInt(-1), Text("π-1".into())],
        vec![BigInt(0), Text("π0".into())],
    ];
    let page = "select * from dst limit 3 offset 9999";
    assert_eq!(db.execute_one(page).unwrap().rows, expected);
    assert!(
        db.execute_one("select * from dst limit 4 offset 20000")
            .unwrap()
            .rows
            .is_empty()
    );
    assert_eq!(
        db.execute_one("select * from dst order by i limit 1")
            .unwrap()
            .rows,
        [expected[1].clone()]
    );
    db = db.restart().unwrap();
    assert_eq!(db.execute_one(page).unwrap().rows, expected);
    assert_eq!(
        db.execute_one("select count(*) from dst").unwrap().rows,
        [vec![BigInt(20000)]]
    );
}

#[test]
fn self_insert_freezes_input_and_edits_respect_transaction_boundaries() {
    let mut db = Session::default();
    db.execute(
        "create table t as select i, concat('a', i) as v from range(2) r(i);
                insert into t select i+2, concat('b', i+10) from t;
                create table saved as select * from t",
    )
    .unwrap();
    let mut other = db.connect();
    db.execute("begin; delete from t where i=2; update t set v='new' where i=3")
        .unwrap();
    assert_eq!(
        db.execute_one("select v from t where i=3").unwrap().rows,
        [vec![Text("new".into())]]
    );
    assert_eq!(
        other.execute_one("select v from t where i=3").unwrap().rows,
        [vec![Text("b11".into())]]
    );
    db.execute("rollback; begin; update t set v='changed' where i=2")
        .unwrap();
    other
        .execute_one("insert into t values (4, 'last')")
        .unwrap();
    db.execute_one("commit").unwrap();
    assert_eq!(
        db.execute_one("select v from t").unwrap().rows,
        ["a0", "a1", "changed", "b11", "last"].map(|s| vec![Text(s.into())])
    );
    assert_eq!(
        db.execute_one("select v from saved").unwrap().rows,
        ["a0", "a1", "b10", "b11"].map(|s| vec![Text(s.into())])
    );
}

#[test]
fn overflow_nulls_and_constraints_use_normal_insert_semantics() {
    let mut db = Session::default();
    db.execute(
        "create table src(i bigint); insert into src values (1),(9223372036854775807);
                create table dst(i bigint, v varchar); insert into dst values (9,'old')",
    )
    .unwrap();
    let insert = "insert into dst select i, concat('n', i+1) from src";
    assert!(db.execute_one(insert).unwrap_err().contains("overflow"));
    assert_eq!(
        db.execute_one("select * from dst").unwrap().rows,
        [vec![BigInt(9), Text("old".into())]]
    );
    db.execute("update src set i=NULL where i>1").unwrap();
    db.execute_one(insert).unwrap();
    assert_eq!(
        db.execute_one("select * from dst limit 2 offset 1")
            .unwrap()
            .rows,
        [
            vec![BigInt(1), Text("n2".into())],
            vec![Null, Text("n".into())]
        ]
    );
    db.execute("delete from src where i is null; update dst set i=8 where i is null; alter table dst add primary key(i)")
        .unwrap();
    assert!(db.execute_one(insert).is_err());
    assert_eq!(
        db.execute_one("select count(*) from dst").unwrap().rows,
        [vec![BigInt(3)]]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn computed_append_and_page_fit_the_debug_worker_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("insert.test");
    // Materializing all strings would need over 300 MiB before row overhead.
    let prefix = "x".repeat(16 * 1024);
    std::fs::write(
        &path,
        format!(
            "load {{TEST_DIR}}/compact.db\n\nstatement ok\nCREATE TABLE src AS SELECT i FROM range(20000) t(i);\n\n\
         statement ok\nCREATE TABLE dst(i BIGINT, label VARCHAR);\n\n\
         query I\nINSERT INTO dst SELECT i+10, concat('{prefix}', i+10) FROM src;\n----\n20000\n\n\
         statement ok\nCHECKPOINT;\n\nrestart\n\nquery IT\nSELECT * FROM dst LIMIT 1 OFFSET 19999;\n----\n20009\t{prefix}20009\n"
        ),
    )
    .unwrap();
    let output = std::process::Command::new("prlimit")
        .env("MALLOC_ARENA_MAX", "2")
        .args(["--as=268435456", "--cpu=2", "--core=0", "--"])
        .arg(env!("CARGO_BIN_EXE_score"))
        .arg("--worker")
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "7\t7\tPASS"
    );
}

#[test]
fn direct_copy_counts_and_isolates_compact_rows() {
    let mut db = Session::default();
    db.execute(
        "create table s as select i from range(3) r(i);
                create table t(i bigint, v varchar);
                insert into t values (9, 'base');
                insert into t select i, concat('n', i) from s",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("create table c as select * from t")
            .unwrap()
            .rows,
        [vec![BigInt(4)]]
    );
    db.execute("update c set v='edited' where i=2; delete from t where i=9")
        .unwrap();
    assert_eq!(
        db.execute_one("select v from c").unwrap().rows,
        ["base", "n0", "n1", "edited"].map(|v| vec![Text(v.into())])
    );
    assert_eq!(
        db.execute_one("select v from t").unwrap().rows,
        ["n0", "n1", "n2"].map(|v| vec![Text(v.into())])
    );
}

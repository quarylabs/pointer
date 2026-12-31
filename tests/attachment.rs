use pointer::{
    Session,
    Value::{Int, Text},
};

#[test]
fn use_switches_real_tables_and_statement_identity() {
    let mut db = Session::default();
    let results = db
        .execute(
            "SET VARIABLE initial_database = current_database();
         CREATE TABLE t(i INTEGER);
         INSERT INTO t VALUES (1);
         PREPARE p AS SELECT current_database(), i FROM t;
         ATTACH ':memory:' AS source;
         EXECUTE p;
         USE source;
         CREATE TABLE t(i INTEGER);
         INSERT INTO t VALUES (2);
         EXECUTE p;
         ATTACH DATABASE ':memory:' AS \"Side DB\";
         USE \"side DB\";
         CREATE TABLE t(i INTEGER);
         INSERT INTO t VALUES (3);
         EXECUTE p;
         USE SOURCE;
         EXECUTE p;
         USE memory;
         SELECT current_database(), getvariable('initial_database'), i FROM t",
        )
        .unwrap();
    for (index, name, value) in [
        (5, "memory", 1),
        (9, "source", 2),
        (14, "side DB", 3),
        (16, "SOURCE", 2),
    ] {
        assert_eq!(results[index].rows, [[Text(name.into()), Int(value)]]);
    }
    assert_eq!(
        results[18].rows,
        [[Text("memory".into()), Text("memory".into()), Int(1)]]
    );
}

#[test]
fn connections_share_attachments_but_not_selection_or_pending_writes() {
    let mut db = Session::default();
    let mut peer = db.connect();
    db.execute("ATTACH ':memory:' AS other; USE other; CREATE TABLE t(i INT); BEGIN; INSERT INTO t VALUES (7)").unwrap();
    assert!(peer.execute_one("FROM t").is_err());
    assert!(db.connect().execute_one("FROM t").is_err());
    peer.execute_one("USE 'other'").unwrap();
    assert_eq!(
        peer.execute_one("SELECT current_catalog(), database_name FROM pragma_database_size() WHERE database_name='other'")
            .unwrap()
            .rows,
        [[Text("other".into()), Text("other".into())]]
    );
    assert!(peer.execute_one("FROM t").unwrap().rows.is_empty());
    db.execute("COMMIT; USE memory").unwrap();
    assert!(db.execute_one("FROM t").is_err());
    assert_eq!(peer.execute_one("FROM t").unwrap().rows, [[Int(7)]]);
    peer.execute("BEGIN; DELETE FROM t").unwrap();
    assert!(peer.execute_one("USE memory").is_err());
    peer.execute_one("ROLLBACK").unwrap();
    assert_eq!(peer.execute_one("FROM t").unwrap().rows, [[Int(7)]]);
}

#[test]
fn invalid_commands_leave_the_selected_catalog_intact() {
    let mut db = Session::default();
    db.execute("ATTACH ':memory:' AS x; USE x; CREATE TABLE t(i INT); INSERT INTO t VALUES (4)")
        .unwrap();
    for sql in [
        "USE missing",
        "ATTACH ':memory:' AS select",
        "ATTACH ':memory:' AS X",
        "ATTACH ':memory:' AS memory",
        "ATTACH ':memory:' AS temp",
        "ATTACH ':memory:' AS system",
        "ATTACH ':memory:' AS main",
        "ATTACH 'file.db' AS y",
        "ATTACH ':memory:' AS y (READ_ONLY)",
        "ATTACH ':memory:' AS y; USE y",
        "USE y",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("SELECT current_database(), i FROM t")
            .unwrap()
            .rows,
        [[Text("x".into()), Int(4)]]
    );
}

#[test]
fn restart_keeps_only_the_temporary_root() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "CREATE TABLE t(i INT); INSERT INTO t VALUES (1);
                ATTACH ':memory:' AS x; USE x; CREATE TABLE t(i INT)",
    )
    .unwrap();
    assert!(db.execute_one("CHECKPOINT").is_err());
    let mut db = db.restart().unwrap();
    assert!(db.execute_one("USE x").is_err());
    assert_eq!(db.execute_one("FROM t").unwrap().rows, [[Int(1)]]);
    db.execute("USE temporary; CHECKPOINT").unwrap();
    db.restart().unwrap();
}

#[test]
fn attachments_inherit_only_the_hosts_csv_access() {
    let mut db = Session::with_csv_reader(|_| Ok("i\n7\n".into()));
    let switch = "ATTACH ':memory:' AS other; USE other";
    let query = "SELECT i FROM read_csv('data/csv/example.csv', header=true)";
    db.execute(switch).unwrap();
    assert_eq!(db.execute_one(query).unwrap().rows, [[Int(7)]]);

    let mut isolated = Session::default();
    isolated.execute(switch).unwrap();
    assert!(isolated.execute_one(query).is_err());
}

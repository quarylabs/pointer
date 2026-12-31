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
fn detach_respects_the_local_default_and_releases_inactive_names() {
    let mut db = Session::default();
    db.execute("ATTACH DATABASE ':memory:' AS varchar; DETACH varchar")
        .unwrap();
    assert!(
        db.execute_one("DETACH varchar")
            .unwrap_err()
            .contains("database not found")
    );
    db.execute(
        "DETACH DATABASE IF EXISTS varchar;
                ATTACH ':memory:' AS \"Side DB\"; USE \"Side DB\"",
    )
    .unwrap();
    for sql in [
        "DETACH \"side DB\"",
        "DETACH DATABASE IF EXISTS \"Side DB\"",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .contains("default database")
        );
    }
    assert!(db.execute_one("DETACH memory").is_err());
    db.execute_one("USE memory").unwrap();
    for sql in [
        "DETACH 'Side DB'",
        "DETACH \"Side DB\"; SELECT 1",
        "DETACH IF missing",
    ] {
        assert!(db.execute_one(sql).is_err());
    }
    db.execute("BEGIN").unwrap();
    assert!(db.execute_one("DETACH \"Side DB\"").is_err());
    db.execute("ROLLBACK; DETACH DATABASE \"SIDE db\"").unwrap();
    assert!(db.execute_one("USE \"Side DB\"").is_err());
}

#[test]
fn peer_selection_tracks_the_name_not_the_detached_tables() {
    let mut db = Session::default();
    let mut peer = db.connect();
    db.execute("ATTACH ':memory:' AS x").unwrap();
    peer.execute(
        "USE X; CREATE TABLE t(i INT); INSERT INTO t VALUES (1);
                  PREPARE p AS SELECT current_database(), i FROM t",
    )
    .unwrap();
    db.execute_one("DETACH x").unwrap();
    for sql in [
        "FROM t",
        "EXECUTE p",
        "SELECT current_database()",
        "CREATE TABLE v(i INT)",
        "USE x",
    ] {
        assert!(peer.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(peer.execute_one("SELECT 42").unwrap().rows, [[Int(42)]]);
    assert_eq!(
        peer.execute_one("VALUES (1), (2) ORDER BY 1 DESC LIMIT 1 OFFSET 1")
            .unwrap()
            .rows,
        [[Int(1)]]
    );
    assert!(peer.execute_one("SELECT 42 LIMIT 1+1").is_err());
    db.execute("ATTACH ':memory:' AS x; USE x; CREATE TABLE t(i INT); INSERT INTO t VALUES (2)")
        .unwrap();
    assert_eq!(
        peer.execute_one("EXECUTE p").unwrap().rows,
        [[Text("X".into()), Int(2)]]
    );
    db.execute("USE memory; DETACH x").unwrap();
    peer.execute_one("USE memory").unwrap();
    assert!(peer.execute_one("FROM t").is_err());
}

#[test]
fn detached_peer_can_still_change_global_settings() {
    let mut db = Session::default();
    let mut peer = db.connect();
    peer.execute("ATTACH ':memory:' AS x; USE x").unwrap();
    db.execute_one("DETACH x").unwrap();
    assert!(
        peer.execute_one("DETACH IF EXISTS X")
            .unwrap_err()
            .contains("default database")
    );
    let read = "SELECT current_setting('threads')";
    let initial = db.execute_one(read).unwrap().rows;
    peer.execute_one("SET GLOBAL threads=2").unwrap();
    assert_eq!(db.execute_one(read).unwrap().rows, [[Int(2)]]);
    assert!(peer.execute_one(read).is_err());
    peer.execute_one("PRAGMA threads=3").unwrap();
    assert_eq!(db.execute_one(read).unwrap().rows, [[Int(3)]]);
    peer.execute_one("RESET threads").unwrap();
    assert_eq!(db.execute_one(read).unwrap().rows, initial);
}

#[test]
fn begin_after_peer_detach_needs_no_catalog_until_access() {
    let mut db = Session::default();
    let mut peer = db.connect();
    peer.execute("ATTACH ':memory:' AS x; USE x").unwrap();
    db.execute_one("DETACH x").unwrap();
    peer.execute("BEGIN; COMMIT; BEGIN").unwrap();
    assert_eq!(peer.execute_one("SELECT 42").unwrap().rows, [[Int(42)]]);
    assert!(peer.execute_one("SELECT current_database()").is_err());
    assert!(peer.execute_one("SELECT 42").is_err());
    peer.execute("ROLLBACK; BEGIN").unwrap();
    assert!(peer.execute_one("CREATE TABLE t(i INT)").is_err());
    peer.execute("ROLLBACK; BEGIN; SELECT 42").unwrap();
    db.execute("ATTACH ':memory:' AS x; USE x; CREATE TABLE t(i INT); INSERT INTO t VALUES (7)")
        .unwrap();
    assert_eq!(peer.execute_one("FROM t").unwrap().rows, [[Int(7)]]);
    peer.execute("INSERT INTO t VALUES (8); COMMIT").unwrap();
    assert_eq!(
        db.execute_one("FROM t ORDER BY i").unwrap().rows,
        [[Int(7)], [Int(8)]]
    );
}

#[test]
fn show_tables_checks_live_attachments_without_replacing_the_snapshot() {
    let mut db = Session::default();
    let mut peer = db.connect();
    db.execute(
        "ATTACH ':memory:' AS d; USE d; CREATE TABLE old AS SELECT 11 AS i;
                BEGIN; FROM old; PREPARE p AS SELECT name FROM (SHOW TABLES)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("EXECUTE p").unwrap().rows,
        [[Text("old".into())]]
    );
    peer.execute_one("DETACH d").unwrap();
    assert!(db.execute_one("SHOW TABLES").unwrap().rows.is_empty());
    assert!(db.execute_one("EXECUTE p").unwrap().rows.is_empty());
    assert_eq!(db.execute_one("FROM old").unwrap().rows, [[Int(11)]]);
    peer.execute_one("ATTACH ':memory:' AS D").unwrap();
    assert!(db.execute_one("SHOW TABLES").unwrap().rows.is_empty());
    peer.execute_one("DETACH D").unwrap();
    peer.execute("ATTACH ':memory:' AS d; USE d; CREATE TABLE new AS SELECT 20 AS i")
        .unwrap();
    assert_eq!(db.execute_one("FROM old").unwrap().rows, [[Int(11)]]);
    db.execute_one("CREATE TABLE IF NOT EXISTS old AS SELECT * FROM (SHOW TABLES)")
        .unwrap();
    assert_eq!(
        db.execute_one("SELECT EXISTS (SELECT * FROM (SHOW TABLES) WHERE FALSE)")
            .unwrap()
            .rows,
        [[pointer::Value::Bool(false)]]
    );
    assert_eq!(db.execute_one("SELECT 42").unwrap().rows, [[Int(42)]]);
    assert!(
        db.execute_one("SHOW TABLES")
            .unwrap_err()
            .contains("already used by a different database")
    );
    assert!(db.execute_one("SELECT 42").is_err());
    db.execute_one("COMMIT").unwrap();
    assert_eq!(
        db.execute_one("SHOW TABLES").unwrap().rows,
        [[Text("new".into())]]
    );
}

#[test]
fn current_database_pins_the_first_reattachment() {
    let mut db = Session::default();
    let mut peer = db.connect();
    peer.execute("ATTACH ':memory:' AS x; USE x").unwrap();
    db.execute_one("DETACH x").unwrap();
    peer.execute_one("BEGIN").unwrap();
    db.execute("ATTACH ':memory:' AS x; USE x; CREATE TABLE t AS SELECT 7 AS i; USE memory")
        .unwrap();
    peer.execute_one("SET VARIABLE saved = current_database()")
        .unwrap();
    db.execute("DETACH x; ATTACH ':memory:' AS x; USE x; CREATE TABLE t AS SELECT 99 AS i")
        .unwrap();
    assert_eq!(peer.execute_one("FROM t").unwrap().rows, [[Int(7)]]);
    peer.execute_one("COMMIT").unwrap();
    assert_eq!(peer.execute_one("FROM t").unwrap().rows, [[Int(99)]]);
}

#[test]
fn pending_writes_never_publish_into_a_replacement_attachment() {
    let mut db = Session::default();
    let mut peer = db.connect();
    db.execute_one("ATTACH ':memory:' AS x").unwrap();
    peer.execute("USE x; CREATE TABLE t(i INT); BEGIN; INSERT INTO t VALUES (1)")
        .unwrap();
    db.execute("DETACH x; ATTACH ':memory:' AS x; USE x; CREATE TABLE t(i INT)")
        .unwrap();
    assert_eq!(peer.execute_one("FROM t").unwrap().rows, [[Int(1)]]);
    peer.execute_one("COMMIT").unwrap();
    assert!(peer.execute_one("FROM t").unwrap().rows.is_empty());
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

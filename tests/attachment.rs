use pointer::{
    Session,
    Value::{Bool, Int, Text, TextList},
};

#[test]
fn show_all_lists_declared_names_and_typed_columns_across_catalogs() {
    let mut db = Session::default();
    let empty = db.execute_one("show all").unwrap();
    assert_eq!(
        empty.names,
        [
            "database",
            "schema",
            "name",
            "column_names",
            "column_types",
            "temporary"
        ]
    );
    assert!(empty.rows.is_empty());
    db.execute(
        r#"attach ':memory:' as Side;
        begin; create schema side.MiX; commit;
        create table "all"(i int);
        create table side.t(z bool);
        create table side.mix.T(A int, B varchar);
        use SIDE"#,
    )
    .unwrap();
    let expected = [
        vec![
            Text("Side".into()),
            Text("MiX".into()),
            Text("T".into()),
            TextList(vec![Some("A".into()), Some("B".into())]),
            TextList(vec![Some("INTEGER".into()), Some("VARCHAR".into())]),
            Bool(false),
        ],
        vec![
            Text("Side".into()),
            Text("main".into()),
            Text("t".into()),
            TextList(vec![Some("z".into())]),
            TextList(vec![Some("BOOLEAN".into())]),
            Bool(false),
        ],
        vec![
            Text("memory".into()),
            Text("main".into()),
            Text("all".into()),
            TextList(vec![Some("i".into())]),
            TextList(vec![Some("INTEGER".into())]),
            Bool(false),
        ],
    ];
    for sql in [
        "show all tables",
        "SHOW ALL",
        "describe all",
        "describe all tables",
        "desc all",
        "desc all tables",
    ] {
        let result = db.execute_one(sql).unwrap();
        assert_eq!(result.names, empty.names);
        assert_eq!(result.rows, expected, "{sql}");
    }
    assert_eq!(
        db.execute_one("show tables").unwrap().rows,
        [[Text("t".into())]]
    );
    db.execute_one("use memory").unwrap();
    assert_eq!(
        db.execute_one(r#"describe "all""#).unwrap().rows[0][0],
        Text("i".into())
    );
}

#[test]
fn show_all_uses_transaction_snapshots_and_private_ddl() {
    let mut db = Session::default();
    db.execute("attach ':memory:' as d; begin; create table d.mine(i int)")
        .unwrap();
    let mut peer = db.connect();
    peer.execute_one("create table d.theirs(i int)").unwrap();
    assert_eq!(
        db.execute_one("show all").unwrap().rows[0][2],
        Text("mine".into())
    );
    db.execute_one("rollback").unwrap();
    assert_eq!(
        db.execute_one("show all").unwrap().rows[0][2],
        Text("theirs".into())
    );
}

#[test]
fn attached_writes_complete_names_from_both_catalogs() {
    let mut db = Session::default();
    db.execute(
        "attach ':memory:' as d;
         create table zzzselected(yyyselected int);
         create table d.zzzattached(yyyattached int);
         create table d.matches as select suggestion from sql_auto_complete('from zzz')
             where suggestion_type='table' and suggestion_score=0;
         insert into d.matches select suggestion from sql_auto_complete('select yyy')
             where suggestion_type='column' and suggestion_score=0",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("from d.matches order by suggestion")
            .unwrap()
            .rows,
        ["yyyattached", "yyyselected", "zzzattached", "zzzselected"].map(|s| [Text(s.into())])
    );
}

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
fn qualified_targets_keep_sources_and_selection_local() {
    let mut db = Session::default();
    db.execute(
        r#"attach ':memory:' as "Side.Db";
        create schema "Side.Db"."s.x";
        create table t as select 7 as "Id";
        create table "Side.Db".t as select * from t;
        insert into "SIDE.DB".main.t select id+1 from t;
        create table "Side.Db"."s.x".t as select * from "side.db".t;
        update "side.db"."s.x".t set id=memory.t.id+3 from t where "side.db"."s.x".t.id=8;
        delete from "Side.Db".t where "Side.Db".t.id=8;
        alter table "Side.Db"."s.x".t rename to u"#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one(r#"describe "side.db"."s.x".u"#)
            .unwrap()
            .rows[0][0],
        Text("Id".into())
    );
    assert_eq!(
        db.execute_one(r#"select * from "side.db"."s.x".u order by id desc limit 1"#)
            .unwrap()
            .rows,
        [[Int(10)]]
    );
    assert_eq!(
        db.execute_one(
            r#"select current_database(), memory.t.id, "side.db".t.id from t, "side.db".t"#
        )
        .unwrap()
        .rows,
        [[Text("memory".into()), Int(7), Int(7)]]
    );
    db.execute(
        r#"drop table "side.db".t; use "SIDE.DB";
        insert into memory.main.t select id from "s.x".u where id=10"#,
    )
    .unwrap();
    assert!(db.execute_one("from t").is_err());
    assert_eq!(
        db.execute_one("select current_catalog(), id from memory.t order by id desc limit 1")
            .unwrap()
            .rows,
        [[Text("SIDE.DB".into()), Int(10)]]
    );
}

#[test]
fn ambiguous_prefixes_require_three_parts() {
    let mut db = Session::default();
    db.execute(
        "attach ':memory:' as d; create table d.t as select 1 as i;
        create schema d; create table memory.d.t as select 2 as i",
    )
    .unwrap();
    for sql in [
        "from d.t",
        "create table d.u(i int)",
        "drop table d.t",
        "insert into D.t values (3)",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .contains("Ambiguous reference"),
            "{sql}"
        );
    }
    assert_eq!(
        db.execute_one("select d.main.t.i, memory.d.t.i from d.main.t, memory.d.t")
            .unwrap()
            .rows,
        [[Int(1), Int(2)]]
    );
    for sql in [
        "from missing.d.t",
        "from d.d.t",
        "select d.main.t.i from d.main.t a",
        "select t.i from d.main.t, memory.d.t",
        "update d.main.t set i=4 from d.main.t",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn attached_snapshots_are_lazy_repeatable_and_share_one_writer() {
    let mut db = Session::default();
    db.execute(
        "attach ':memory:' as d; attach ':memory:' as e;
        create table d.t(i int); create table e.t(i int); begin",
    )
    .unwrap();
    let mut peer = db.connect();
    peer.execute_one("insert into d.t values (1)").unwrap();
    assert_eq!(db.execute_one("from d.t").unwrap().rows, [[Int(1)]]);
    peer.execute("insert into d.t values (2); insert into e.t values (3)")
        .unwrap();
    db.execute(
        "insert into d.main.t select * from e.t; create schema d.s; create table d.s.u as from d.t",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("from d.s.u order by i").unwrap().rows,
        [[Int(1)], [Int(3)]]
    );
    assert!(peer.execute_one("from d.s.u").is_err());
    db.execute_one("commit").unwrap();
    assert_eq!(
        peer.execute_one("from d.t order by i").unwrap().rows,
        [[Int(1)], [Int(2)], [Int(3)]]
    );
    db.execute("begin; delete from d.t").unwrap();
    assert!(
        db.execute_one("insert into e.t values (4)")
            .unwrap_err()
            .contains("single attached database")
    );
    db.execute("commit; begin; create table t(i int)").unwrap();
    assert!(db.execute_one("drop table d.t").is_err());
    db.execute_one("rollback").unwrap();
    assert!(db.execute_one("from t").is_err());
    assert_eq!(
        db.execute_one("from d.t order by i").unwrap().rows,
        [[Int(1)], [Int(2)], [Int(3)]]
    );
}

#[test]
fn qualified_reads_include_pending_rows_and_rebind_on_execute() {
    let mut db = Session::default();
    db.execute(
        "attach ':memory:' as d; create table d.t(i int);
        prepare p as select d.main.t.i from d.t;
        use d; begin; insert into t values (5); update d.t set i=d.t.i+1;
        set variable n=(select i from d.t)",
    )
    .unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Int(6)]]);
    assert_eq!(
        db.execute_one("select getvariable('n')").unwrap().rows,
        [[Int(6)]]
    );
    db.execute("rollback; use memory").unwrap();
    assert!(db.execute_one("execute p").unwrap().rows.is_empty());
}

#[test]
fn qualified_returning_and_conflicting_commit() {
    let mut db = Session::default();
    db.execute("attach ':memory:' as d; create table d.t(i int)")
        .unwrap();
    assert_eq!(
        db.execute_one("insert into d.t values (42) returning d.t.i")
            .unwrap()
            .rows,
        [[Int(42)]]
    );
    db.execute("begin; create table d.u(i int)").unwrap();
    assert_eq!(
        db.execute_one("update d.t set i=i+1 returning d.main.t.i")
            .unwrap()
            .rows,
        [[Int(43)]]
    );
    let mut peer = db.connect();
    peer.execute_one("update d.t set i=0").unwrap();
    assert!(db.execute_one("commit").is_err());
    assert!(peer.execute_one("from d.u").is_err());
    assert_eq!(
        peer.execute_one("delete from d.t returning d.t.i")
            .unwrap()
            .rows,
        [[Int(0)]]
    );
}

use pointer::{
    Session,
    Value::{Int, Text},
};

#[test]
fn qualified_tables_keep_distinct_keys_and_local_bindings() {
    let mut db = Session::default();
    db.execute(
        r#"create schema Sales;
        create schema if not exists SALES;
        create table main.t(i int);
        insert into t values (1);
        create table sales.t(i int);
        begin;
        insert into Sales.t values (2),(3);
        update sales.t set i=t.i+10 where t.i=2;
        delete from sales.t where t.i=3;
        commit;
        create table "sales.t" as select 5 as i"#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one(r#"select a.i,b.i,c.i from t a, SALES.t b, "sales.t" c"#)
            .unwrap()
            .rows,
        [vec![Int(1), Int(12), Int(5)]]
    );
    assert_eq!(
        db.execute_one("show tables").unwrap().rows,
        [vec![Text("sales.t".into())], vec![Text("t".into())]]
    );
    db.execute_one("alter table sales.t rename to u").unwrap();
    assert_eq!(
        db.execute_one("select u.i from sales.u").unwrap().rows,
        [vec![Int(12)]]
    );
    assert!(db.execute_one("from sales.t").is_err());
    assert!(db.execute_one("from u").is_err());
    db.execute_one("drop table sales.u").unwrap();
    assert!(db.execute_one("describe sales.u").is_err());
    assert_eq!(db.execute_one("from main.t").unwrap().rows, [vec![Int(1)]]);
}

#[test]
fn creation_checks_schema_in_the_selected_catalog() {
    let mut db = Session::default();
    db.execute(
        "create schema s; create table s.t as select 1 as i;
        attach ':memory:' as side; use side",
    )
    .unwrap();
    assert!(db.execute_one("create table s.t(i int)").is_err());
    assert!(db.execute_one("create table s.t as select 1 as i").is_err());
    db.execute("create schema S; create table s.t as select 42 as i")
        .unwrap();
    assert_eq!(db.execute_one("from s.t").unwrap().rows, [vec![Int(42)]]);
    db.execute_one("use memory").unwrap();
    assert_eq!(db.execute_one("from s.t").unwrap().rows, [vec![Int(1)]]);
    for sql in [
        "create schema S",
        "create schema main",
        "create schema pg_catalog",
        "create schema information_schema",
        "create schema missing.other",
        "from side.s.t",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn qualified_schema_creation_targets_only_the_named_catalog() {
    let mut db = Session::default();
    db.execute(
        r#"attach ':memory:' as "Side.Db";
        create schema "Side.Db"."a.b";
        create schema if not exists "SIDE.DB"."A.B";
        create schema "Side.Db.a.b";
        create table "Side.Db.a.b".t as select 1 as i"#,
    )
    .unwrap();
    assert!(db.execute_one(r#"create table "a.b".t(i int)"#).is_err());
    db.execute(
        r#"use "Side.Db";
        create table "a.b".t as select 2 as i;
        begin; create schema memory.x"#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one(r#"select current_database(), i from "a.b".t"#)
            .unwrap()
            .rows,
        [vec![Text("Side.Db".into()), Int(2)]]
    );
    db.execute(
        r#"commit; use memory;
        create table x.t as select * from "Side.Db.a.b".t"#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select current_database(), i from x.t")
            .unwrap()
            .rows,
        [vec![Text("memory".into()), Int(1)]]
    );
}

#[test]
fn qualified_schema_errors_do_not_fall_back_to_the_active_catalog() {
    let mut db = Session::default();
    db.execute(
        "attach ':memory:' as side; create schema side.s;
        create schema if not exists side.pg_catalog",
    )
    .unwrap();
    for (sql, message) in [
        (
            "create schema if not exists Missing.s",
            r#""Missing" is not a catalog or schema"#,
        ),
        (
            "create schema side.S",
            r#"Schema with name "S" already exists"#,
        ),
        ("create schema side.main", "already exists"),
        ("create schema side.information_schema", "already exists"),
        ("create schema system.s", "system catalog"),
        ("create schema temp.s", "temporary catalog"),
    ] {
        assert!(db.execute_one(sql).unwrap_err().contains(message), "{sql}");
    }
    db.execute_one("create schema side.s.child").unwrap();
    db.execute_one("create schema s").unwrap();
}

#[test]
fn qualified_schemas_have_one_transactional_writer() {
    let mut db = Session::default();
    db.execute(
        "attach ':memory:' as side; begin; create schema side.s;
        create schema if not exists SIDE.S",
    )
    .unwrap();
    let mut peer = db.connect();
    peer.execute_one("use side").unwrap();
    assert!(peer.execute_one("create table s.t(i int)").is_err());
    db.execute_one("commit").unwrap();
    peer.execute(
        "begin; create schema side.local; create table local.t(i int); commit;
        create table s.t(i int)",
    )
    .unwrap();

    db.execute(
        "begin; create schema side.a; rollback;
        begin; create schema side.a",
    )
    .unwrap();
    assert!(db.execute_one("create table t(i int)").is_err());
    db.execute("commit; begin; create schema memory.b").unwrap();
    assert!(db.execute_one("create schema side.a").is_err());
    db.execute("commit; create schema b").unwrap();
    peer.execute_one("create schema a").unwrap();
}

#[test]
fn conflicting_qualified_schema_commit_publishes_nothing() {
    let mut db = Session::default();
    db.execute("attach ':memory:' as d; begin; create schema d.a; create schema d.b")
        .unwrap();
    let mut peer = db.connect();
    peer.execute("use d; create schema b").unwrap();
    assert!(db.execute_one("commit").is_err());
    peer.execute_one("create schema a").unwrap();
}

#[test]
fn schemas_publish_atomically_and_survive_restart_even_when_empty() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute("begin; create schema s; rollback").unwrap();
    let mut other = db.connect();
    db.execute("begin; create schema s; create table s.t(i int)")
        .unwrap();
    assert!(other.execute_one("create table s.t(i int)").is_err());
    other
        .execute("begin; create schema s; create table s.lost(x int)")
        .unwrap();
    db.execute_one("commit").unwrap();
    assert!(other.execute_one("commit").is_err());
    assert!(db.execute_one("from s.lost").is_err());
    other
        .execute(r#"create schema "a.b"; insert into s.t values (7)"#)
        .unwrap();
    drop(other);
    let mut db = db.restart().unwrap();
    db.execute_one(r#"create table "a.b".t as select * from s.t"#)
        .unwrap();
    assert_eq!(
        db.execute_one(r#"from "a.b".t"#).unwrap().rows,
        [vec![Int(7)]]
    );
    assert_eq!(
        db.execute_one("describe s.t").unwrap().rows[0][0],
        Text("i".into())
    );
}

#[test]
fn update_distinguishes_unaliased_sources_by_schema() {
    let mut db = Session::default();
    db.execute(
        "create schema a; create schema b;
                create table a.t as select 1 as v;
                create table b.t as select 2 as n;
                update a.t set v=n from b.t",
    )
    .unwrap();
    assert_eq!(db.execute_one("from a.t").unwrap().rows, [vec![Int(2)]]);
    assert!(db.execute_one("update a.t set v=3 from a.t").is_err());
}

#[test]
fn schema_qualified_columns_disambiguate_join_inputs() {
    let mut db = Session::default();
    db.execute(
        "create schema a; create schema b;
        create table a.t as select 1 as id, 3 as v;
        create table b.t as select 1 as id, 9 as v;
        update a.t set v=b.t.v from b.t where a.t.id=b.t.id",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select a.t.v,b.t.id from a.t join b.t on a.t.id=b.t.id")
            .unwrap()
            .rows,
        [vec![Int(9), Int(1)]]
    );
    assert!(db.execute_one("select a.t.id from b.t").is_err());
    assert!(db.execute_one("select a.t.id from a.t x").is_err());
}

#[test]
fn nested_schema_identity_preserves_component_boundaries_across_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        r#"create schema A; create schema a.B;
           create schema if not exists A.b;
           create schema a.b.c; create schema "a.b"; create schema "a.b".c;
           create schema a."b.c"; create schema main.b;
           create schema a.main; create schema a.pg_catalog"#,
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    for path in ["a.b", "a.B.C", r#""A.B".C"#, r#"a."B.C""#, "main.b"] {
        let sql = format!("create schema {path}");
        assert!(
            db.execute_one(&sql).unwrap_err().contains("already exists"),
            "{sql}"
        );
    }
    db.execute_one("create schema a.b.c.d").unwrap();
    assert!(db.execute_one("create table b.t(i int)").is_err());
}

#[test]
fn nested_schema_resolution_prefers_catalog_and_reports_first_missing_parent() {
    let mut db = Session::default();
    db.execute(
        "create schema side; create schema side.s;
         attach ':memory:' as side; create schema memory.side.s.child",
    )
    .unwrap();
    for (sql, message) in [
        (
            r#"create schema side."".x"#,
            "Parser Error: Empty schema name not supported",
        ),
        (
            r#"create schema memory.side."""#,
            "Catalog Error: Empty Schema name not supported",
        ),
        (
            "create schema side.s.child",
            r#"Catalog Error: "s" is not a catalog or schema"#,
        ),
        (
            "create schema if not exists side.s.child",
            r#"Catalog Error: "s" is not a catalog or schema"#,
        ),
        (
            "create schema memory.side.Missing.next.x",
            "Catalog Error: Schema with name Missing does not exist!",
        ),
        (
            "create schema if not exists memory.side.s.Missing.x",
            "Catalog Error: Schema with name Missing does not exist!",
        ),
        (
            "create schema memory.side.s.CHILD",
            r#"Catalog Error: Schema with name "CHILD" already exists!"#,
        ),
        (
            "create schema information_schema.child",
            "Binder Error: Cannot create schema in system catalog",
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap_err(), message, "{sql}");
    }
    db.execute("create schema side.s; create schema side.s.child; use side")
        .unwrap();
    assert!(
        db.execute_one("create schema s.child")
            .unwrap_err()
            .contains("already exists")
    );
}

#[test]
fn nested_schema_writes_share_the_target_snapshot() {
    let mut db = Session::default();
    db.execute(
        "attach ':memory:' as d; begin; create schema d.p;
                create schema d.p.c; create schema d.p.c.g; rollback;
                begin; create schema d.p; create schema d.p.c; commit",
    )
    .unwrap();
    let mut peer = db.connect();
    db.execute("begin; create schema d.p.c.g; create schema d.p.c.g.x")
        .unwrap();
    peer.execute_one("use d").unwrap();
    assert!(
        peer.execute_one("create schema p.c.g")
            .unwrap_err()
            .contains("write-write conflict")
    );
    db.execute_one("commit").unwrap();
    peer.execute_one("create schema p.c.g.x.y").unwrap();
}

#[test]
fn concurrent_nested_creation_rejects_the_second_writer_before_rollback() {
    let mut db = Session::default();
    db.execute("attach ':memory:' as d; create schema d.a; begin; create schema d.a.c")
        .unwrap();
    let mut peer = db.connect();
    for sql in ["create schema d.a.c", "create schema if not exists D.A.C"] {
        assert_eq!(
            peer.execute_one(sql).unwrap_err(),
            r#"TransactionContext Error: Catalog write-write conflict on create with "Schema\0a\0\0Schema\0a\0c""#
        );
    }
    db.execute_one("rollback").unwrap();
    assert_eq!(
        db.execute_one("create schema d.a.c.z").unwrap_err(),
        "Catalog Error: Schema with name c does not exist!"
    );
    peer.execute_one("create schema d.a.c").unwrap();
}

#[test]
fn nested_schema_claims_are_path_local_and_released_on_disconnect() {
    let mut db = Session::default();
    db.execute("create schema p; create schema q; begin; create schema p.c; create schema if not exists p.C").unwrap();
    let mut peer = db.connect();
    peer.execute(r#"create schema "p.c"; create schema q.c; create schema p.other; begin"#)
        .unwrap();
    assert!(
        peer.execute_one("create schema p.c")
            .unwrap_err()
            .contains("write-write conflict")
    );
    peer.execute_one("rollback").unwrap();
    assert!(
        db.execute_one("create schema p.other")
            .unwrap_err()
            .contains("write-write conflict")
    );
    drop(db);
    peer.execute_one("create schema p.c").unwrap();
}

#[test]
fn nested_table_keys_and_bindings_preserve_quoted_dots() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        r#"create schema a; create schema a.b; create schema "a.b";
           create table "a.b".t as select 11 as i;
           create table a.b.t as select 22 as i"#,
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one(r#"select A.B.t.i, "a.b".t.i from a.b.t, "a.b".t"#)
            .unwrap()
            .rows,
        [vec![Int(22), Int(11)]]
    );
    for sql in [
        "select a.b.t.i from a.b.t x",
        "select a.t.i from a.b.t",
        r#"select "a.b".t.i from a.b.t"#,
        r#"select t.i from a.b.t, "a.b".t"#,
        "create table a.missing.t(i int)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    db.execute(r#"update a.b.t set i=a.b.t.i+"a.b".t.i from "a.b".t"#)
        .unwrap();
    assert_eq!(
        db.execute_one("select b.t.i from a.b.t").unwrap().rows,
        [vec![Int(33)]]
    );
    assert_eq!(
        db.execute_one(r#"from "a.b".t"#).unwrap().rows,
        [vec![Int(11)]]
    );
}

#[test]
fn nested_tables_in_selected_catalog_keep_the_full_parent_path() {
    let mut db = Session::default();
    db.execute(
        "attach ':memory:' as d; create schema d.a; create schema d.a.b;
         create schema d.a.b.c; use d;
         create table a.b.c.t(i int); insert into A.B.C.t values (42);
         alter table a.b.c.t rename to u",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select b.c.u.i from a.b.c.u").unwrap().rows,
        [vec![Int(42)]]
    );
    db.execute("begin; drop table a.b.c.u; rollback; describe a.b.c.u")
        .unwrap();
    db.execute_one("use memory").unwrap();
    assert!(db.execute_one("from a.b.c.u").is_err());
}

#[test]
fn attached_catalog_shadows_nested_tables_without_local_fallback() {
    let mut db = Session::default();
    db.execute(
        "create schema side; create schema side.s;
                create table side.s.t as select 42 as i;
                prepare p as select * from side.s.t;
                attach ':memory:' as SIDE",
    )
    .unwrap();
    for sql in [
        "execute p",
        "from side.s.t",
        "insert into side.s.t values (7)",
        "create table side.s.u(i int)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn reserved_catalog_roots_do_not_fall_back_to_nested_schemas() {
    for root in ["temp", "system"] {
        let mut db = Session::default();
        db.execute(&format!(
            "create schema {root}; create schema memory.{root}.jobs"
        ))
        .unwrap();
        assert!(
            db.execute_one(&format!("create table {root}.jobs.t(i int)"))
                .is_err()
        );
    }
}

#[test]
fn nested_mutation_targets_bind_in_returning_and_upsert() {
    let mut db = Session::default();
    db.execute(
        "create schema a; create schema a.b;
                create table a.b.t(i int primary key, v int)",
    )
    .unwrap();
    for (sql, value) in [
        ("insert into a.b.t values (1,3) returning a.b.t.v", 3),
        (
            "insert into a.b.t values (1,4) on conflict(i) do update set v=a.b.t.v+excluded.v returning a.b.t.v",
            7,
        ),
        ("update a.b.t set v=v+1 returning a.b.t.v", 8),
        ("delete from a.b.t returning a.b.t.v", 8),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Int(value)]]);
    }
}

#[test]
fn returning_binds_the_same_target_as_the_write() {
    let mut db = Session::default();
    db.execute("create schema s; create table s.t(v int)")
        .unwrap();
    for (sql, value) in [
        ("insert into s.t values (1) returning s.t.v", 1),
        ("update s.t set v=3 returning s.t.v", 3),
        ("delete from s.t returning s.t.v", 3),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Int(value)]]);
    }
}

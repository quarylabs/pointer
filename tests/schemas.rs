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
        "create schema side.other",
        "from side.s.t",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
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

#[test]
fn ctes_shadow_only_unqualified_tables() {
    let mut db = Session::default();
    db.execute(
        "create schema s; create table t as select 1 as i;
                create table s.t as select 2 as i",
    )
    .unwrap();
    assert_eq!(
        db.execute_one(
            "with t as (select 3 as i)
            select x.i,y.i,z.i from t x,main.t y,s.t z"
        )
        .unwrap()
        .rows,
        [vec![Int(3), Int(1), Int(2)]]
    );
    assert!(
        db.execute_one("with t as (select 3 as i) select main.t.i from t")
            .is_err()
    );
    db.execute_one("create or replace table s.t as with t as (select 4 as i) select i from t")
        .unwrap();
    assert_eq!(
        db.execute_one("select s.t.i, main.t.i from s.t,main.t")
            .unwrap()
            .rows,
        [vec![Int(4), Int(1)]]
    );
}

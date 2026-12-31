use pointer::{
    Session,
    Value::{Int, Text},
};

#[test]
fn quoted_components_round_trip_and_errors_leave_the_path_intact() {
    let mut db = Session::default();
    db.execute(
        r#"
        create schema "sch,ema""name";
        set search_path = '"sch,ema""name"';
        create table t as select 42 as i;
    "#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one(r#"from "sch,ema""name".t"#).unwrap().rows,
        [[Int(42)]]
    );
    assert_eq!(
        db.execute_one("select current_schema(), current_setting('schema')")
            .unwrap()
            .rows,
        [[
            Text("sch,ema\"name".into()),
            Text(r#""sch,ema""name""#.into())
        ]]
    );
    db.execute(
        r#"create schema prequotedsuffix;
        set search_path = 'pre"quoted"suffix,"sch,ema""name"';
        set search_path = current_setting('search_path')"#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one(r#"set search_path = '"unterminated'"#)
            .unwrap_err(),
        "Parser Error: Unterminated quote in qualified name!"
    );
    for invalid in [
        "set schema='main,prequotedsuffix'",
        "set search_path='main,missing'",
        "set search_path='main,,main'",
        "set global schema=main",
    ] {
        assert!(db.execute_one(invalid).is_err());
    }
    assert_eq!(
        db.execute_one("select pg_catalog.current_schema(), i from t")
            .unwrap()
            .rows,
        [[Text("prequotedsuffix".into()), Int(42)]]
    );
}

#[test]
fn binding_uses_first_match_but_creation_uses_first_entry() {
    let mut db = Session::default();
    db.execute(
        "create schema a; create schema b;
        create table t as select 1 i; create table b.t as select 2 i;
        set session search_path to 'a,b,b';
        prepare p as select i from t;
        begin; update t set i=3; commit;
        create table t as select i+1 as i from t",
    )
    .unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Int(4)]]);
    assert_eq!(db.execute_one("from b.t").unwrap().rows, [[Int(3)]]);
    assert_eq!(
        db.execute_one("show tables").unwrap().rows,
        vec![vec![Text("t".into())]; 3]
    );
    assert_eq!(db.connect().execute_one("from t").unwrap().rows, [[Int(1)]]);
    db.execute("set search_path='b,a'; drop table t").unwrap();
    assert!(db.execute_one("from b.t").is_err());
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Int(4)]]);
    db.execute("set schema=b").unwrap();
    assert_eq!(db.execute_one("execute p").unwrap().rows, [[Int(1)]]);
    db.execute("set session schema 'A'; alter table t rename to renamed")
        .unwrap();
    assert_eq!(
        db.execute_one("select current_schema(),i from a.renamed")
            .unwrap()
            .rows,
        [[Text("A".into()), Int(4)]]
    );
    db.execute_one("reset schema").unwrap();
    assert_eq!(
        db.execute_one("select current_schema(),main.current_setting('search_path')")
            .unwrap()
            .rows,
        [[Text("main".into()), Text(String::new())]]
    );
}

#[test]
fn catalog_paths_preserve_quoted_dots_and_route_transaction_writes() {
    let mut db = Session::default();
    db.execute(
        r#"attach ':memory:' as "side.db";
        create schema "side.db"."a.b"; create schema local_s;
        create table local_s.t as select 7 i;
        set search_path='"side.db"."a.b",local_s';
        begin; insert into t values (8); commit;
        create table copy_t as from t"#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one(r#"from "side.db"."a.b".copy_t order by i"#)
            .unwrap()
            .rows,
        [[Int(7)], [Int(8)]]
    );
    assert_eq!(
        db.execute_one("select current_database(),current_schema(),current_setting('search_path')")
            .unwrap()
            .rows,
        [[
            Text("side.db".into()),
            Text("a.b".into()),
            Text(r#""side.db"."a.b",memory.local_s"#.into())
        ]]
    );
    db.execute("reset search_path; set schema='local_s'")
        .unwrap();
    assert_eq!(
        db.execute_one("from t order by i").unwrap().rows,
        [[Int(7)], [Int(8)]]
    );
    db.execute("use memory").unwrap();
    assert!(db.execute_one("from t").is_err());
}

#[test]
fn use_resolves_a_single_name_without_reparsing_separators() {
    let mut db = Session::default();
    db.execute(
        r#"create schema "a.b"; use 'a.b'; create table t(i int);
        use main; insert into "a.b".t values (42); use "a.b""#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select current_schema(),i from t")
            .unwrap()
            .rows,
        [[Text("a.b".into()), Int(42)]]
    );
    assert!(db.execute_one("use 'memory'.main").is_err());
}

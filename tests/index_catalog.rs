use pointer::{Session, Value};

fn indexes(db: &mut Session) -> Vec<Vec<Value>> {
    db.execute_one(
        "select index_name, index_oid, table_oid from duckdb_indexes() order by index_name",
    )
    .unwrap()
    .rows
}

#[test]
fn explicit_indexes_report_declared_names_and_current_slots() {
    let mut db = Session::default();
    let empty = db.execute_one("select * from duckdb_indexes()").unwrap();
    assert_eq!(
        empty.names,
        [
            "database_name",
            "database_oid",
            "schema_name",
            "schema_oid",
            "index_name",
            "index_oid",
            "table_name",
            "table_oid",
            "comment",
            "tags",
            "is_unique",
            "is_primary",
            "expressions",
            "sql"
        ]
    );
    assert!(empty.rows.is_empty());
    assert!(db.execute_one("select * from duckdb_indexes(1)").is_err());
    db.execute(
        r#"create table "My Table"(x int, "select" int, k int primary key);
        create index "A""B" on "My Table"("select");
        create index if not exists "a""b" on "My Table"(x)"#,
    )
    .unwrap();
    assert!(db.execute_one(r#"alter table "My Table" drop x"#).is_err());
    let result = db
        .execute_one(
            "select i.database_name, schema_name, index_name, table_name,
        comment, tags, is_unique, is_primary, expressions, sql
        from duckdb_indexes() as i where i.table_name = 'My Table'",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Value::Text("memory".into()),
            Value::Text("main".into()),
            Value::Text("A\"B".into()),
            Value::Text("My Table".into()),
            Value::Null,
            Value::Text("{}".into()),
            Value::Bool(false),
            Value::Bool(false),
            Value::Text("[\"select\"]".into()),
            Value::Text(r#"CREATE INDEX "A""B" ON "My Table"("select");"#.into()),
        ]]
    );
    db.execute("drop table \"My Table\"").unwrap();
    assert!(indexes(&mut db).is_empty());
}

#[test]
fn optional_clause_keyword_round_trips_as_index_name() {
    let mut db = Session::default();
    db.execute(r#"create table t(i int); create index "If" on t(i)"#)
        .unwrap();
    let result = db.execute_one("select sql from duckdb_indexes()").unwrap();
    let Value::Text(sql) = &result.rows[0][0] else {
        panic!()
    };
    db.execute(r#"drop index "If""#).unwrap();
    db.execute_one(sql).unwrap();
    assert_eq!(indexes(&mut db)[0][0], Value::Text("If".into()));
}

#[test]
fn catalog_preserves_art_spelling_per_name_across_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(k int);
         create index x on t using ART(k);
         create index y on t using art(K);
         create index z on t using ArT(k);
         create index h on t(K)",
    )
    .unwrap();
    let query = "select index_name, expressions, sql from duckdb_indexes() order by index_name";
    let expected = [
        ["h", "[K]", "CREATE INDEX h ON t(K);"],
        ["x", "[k]", "CREATE INDEX x ON t(k);"],
        ["y", "[K]", "CREATE INDEX y ON t USING art (K);"],
        ["z", "[k]", "CREATE INDEX z ON t USING ArT (k);"],
    ]
    .map(|row| row.map(|s| Value::Text(s.into())).to_vec());
    assert_eq!(db.execute_one(query).unwrap().rows, expected);
    let mut db = db.restart().unwrap();
    assert_eq!(db.execute_one(query).unwrap().rows, expected);
}

#[test]
fn restart_preserves_each_shared_index_definition() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table Items(k int); create index Alpha on Items(k);
         create index Beta on Items(K)",
    )
    .unwrap();
    let query = "select index_name, expressions, sql from duckdb_indexes() order by index_name";
    let before = db.execute_one(query).unwrap().rows;
    assert_eq!(before.len(), 2);
    let mut db = db.restart().unwrap();
    assert_eq!(db.execute_one(query).unwrap().rows, before);
}

#[test]
fn rejected_case_only_rename_preserves_each_shared_name() {
    let mut db = Session::default();
    db.execute(
        "create table t(keycol int); create index a on t(keycol);
        create index b on t(KEYCOL)",
    )
    .unwrap();
    assert!(
        db.execute_one("alter table t rename column keycol to KeyCol")
            .is_err()
    );
    let rows = db
        .execute_one("select expressions, sql from duckdb_indexes() order by sql")
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [("a", "keycol"), ("b", "KEYCOL")].map(|(name, column)| vec![
            Value::Text(format!("[{column}]")),
            Value::Text(format!("CREATE INDEX {name} ON t({column});")),
        ])
    );
}

#[test]
fn shared_keys_have_independent_snapshot_identities() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create table t(k int); insert into t values (1); create index Alpha on t(k)")
        .unwrap();
    let first = indexes(&mut a);
    assert_eq!(first[0][0], Value::Text("Alpha".into()));
    b.execute("begin").unwrap();
    a.execute("begin; create index Beta on t(K)").unwrap();
    let both = indexes(&mut a);
    assert_eq!(both.len(), 2);
    assert_eq!(both[0], first[0]);
    assert_ne!(both[0][1], both[1][1]);
    assert_eq!(both[0][2], both[1][2]);
    assert_eq!(
        a.execute_one("select sql from duckdb_indexes() order by sql")
            .unwrap()
            .rows,
        [
            vec![Value::Text("CREATE INDEX Alpha ON t(k);".into())],
            vec![Value::Text("CREATE INDEX Beta ON t(K);".into())]
        ]
    );
    assert_eq!(indexes(&mut b), first);
    a.execute("commit").unwrap();
    assert_eq!(indexes(&mut b), first);
    b.execute("commit").unwrap();
    assert_eq!(indexes(&mut b), both);
    a.execute("begin; drop index ALPHA; create index gamma on t(k)")
        .unwrap();
    assert_eq!(indexes(&mut a)[0], both[1]);
    assert_eq!(indexes(&mut b), both);
    a.execute("rollback").unwrap();
    assert_eq!(indexes(&mut a), both);
    a.execute("begin; drop index alpha; commit").unwrap();
    assert_eq!(indexes(&mut b), both[1..]);
    a.execute("begin").unwrap();
    assert!(a.execute_one("alter table t rename to u").is_err());
    a.execute("rollback").unwrap();
    assert_eq!(
        a.execute_one("select sql from duckdb_indexes()")
            .unwrap()
            .rows,
        [vec![Value::Text("CREATE INDEX Beta ON t(K);".into())]]
    );
    a.execute("drop index beta; create index Beta on t(k)")
        .unwrap();
    assert_ne!(indexes(&mut b)[0][1], both[1][1]);
    a.execute("drop index beta").unwrap();
    assert_eq!(
        b.execute_one("select count(*) from duckdb_indexes() where table_name = 't'")
            .unwrap()
            .rows,
        [vec![Value::BigInt(0)]]
    );
}

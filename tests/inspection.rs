use Value::Null;
use pointer::{Session, Value};

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn described_defaults_preserve_integer_casts_before_folding() {
    let mut db = Session::default();
    db.execute_one("create table a(i bigint default 2147483647::bigint + 1)")
        .unwrap();
    let default = &db.execute_one("describe a").unwrap().rows[0][4];
    assert_eq!(*default, text("(CAST(2147483647 AS BIGINT) + 1)"));
    db.execute_one(&format!("create table b(i bigint default {default})"))
        .unwrap();
}

#[test]
fn restart_preserves_committed_spelling_and_default_expressions() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(Id int primary key, Flag bool default 4 not between 1 and 2 + 1);
         alter table t rename to MixedCase;
         alter table MixedCase rename column Id to ItemId;
         insert into MixedCase(ItemId) values (1)",
    )
    .unwrap();
    let before = db.execute_one("describe mixedcase").unwrap().rows;
    db.execute("begin; alter table mixedcase alter flag drop default")
        .unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("show tables").unwrap().rows,
        [vec![text("MixedCase")]]
    );
    assert_eq!(db.execute_one("describe mixedcase").unwrap().rows, before);
    db.execute_one("insert into mixedcase(itemid) values (2)")
        .unwrap();
    assert_eq!(
        db.execute_one("select flag from mixedcase").unwrap().rows,
        [vec![Value::Bool(true)], vec![Value::Bool(true)]]
    );
    assert!(
        db.execute_one("insert into mixedcase(itemid) values (1)")
            .is_err()
    );
}

#[test]
fn visibility_follows_local_ddl_and_connection_snapshots() {
    let mut a = Session::default();
    let mut b = a.connect();
    let empty = a.execute_one("show tables").unwrap();
    assert_eq!(empty.names, ["name"]);
    assert!(empty.rows.is_empty());
    a.execute(
        "create table z(i int); begin; alter table z rename to Beta;
               create table alpha(i int); alter table Beta add Flag bool",
    )
    .unwrap();
    b.execute_one("begin").unwrap();
    assert_eq!(
        a.execute_one("SHOW TABLES").unwrap().rows,
        [vec![text("Beta")], vec![text("alpha")]]
    );
    assert_eq!(a.execute_one("describe beta").unwrap().rows.len(), 2);
    a.execute_one("commit").unwrap();
    assert_eq!(
        b.execute_one("show tables").unwrap().rows,
        [vec![text("z")]]
    );
    assert_eq!(b.execute_one("describe z").unwrap().rows.len(), 1);
    b.execute("commit; begin; drop table alpha; alter table beta drop column flag")
        .unwrap();
    assert_eq!(
        b.execute_one("show tables").unwrap().rows,
        [vec![text("Beta")]]
    );
    b.execute_one("rollback").unwrap();
    assert_eq!(b.execute_one("describe tables").unwrap().rows.len(), 2);
    assert_eq!(b.execute_one("desc beta").unwrap().rows.len(), 2);
}

#[test]
fn describes_declared_columns_without_reading_rows() {
    let mut db = Session::default();
    db.execute_one(r#"create table "Odd.Name" ("Id" int, b integer, s text unique default 'it''s', f real not null, d double default null, primary key("id",b))"#).unwrap();
    let out = db.execute_one(r#"describe main."odd.name""#).unwrap();
    assert_eq!(
        out.names,
        [
            "column_name",
            "column_type",
            "null",
            "key",
            "default",
            "extra"
        ]
    );
    assert_eq!(
        out.rows,
        [
            vec![
                text("Id"),
                text("INTEGER"),
                text("NO"),
                text("PRI"),
                Null,
                Null
            ],
            vec![
                text("b"),
                text("INTEGER"),
                text("NO"),
                text("PRI"),
                Null,
                Null
            ],
            vec![
                text("s"),
                text("VARCHAR"),
                text("YES"),
                text("UNI"),
                text("'it''s'"),
                Null
            ],
            vec![text("f"), text("FLOAT"), text("NO"), Null, Null, Null],
            vec![
                text("d"),
                text("DOUBLE"),
                text("YES"),
                Null,
                text("NULL"),
                Null
            ],
        ]
    );
}

#[test]
fn alterations_keep_metadata_aligned_and_queryable() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int, b int default 2, c int);
                alter table t drop a; alter table t rename b to Cost;
                alter table t alter cost type double;
                alter table t alter cost set default 1+2;
                alter table t add Enabled boolean;
                alter table t add primary key(c)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("show t").unwrap().rows,
        [
            vec![
                text("Cost"),
                text("DOUBLE"),
                text("YES"),
                Null,
                text("(1 + 2)"),
                Null
            ],
            vec![
                text("c"),
                text("INTEGER"),
                text("NO"),
                text("PRI"),
                Null,
                Null
            ],
            vec![
                text("Enabled"),
                text("BOOLEAN"),
                text("YES"),
                Null,
                Null,
                Null
            ],
        ]
    );
    db.execute(
        "alter table t alter cost drop default; create table copy_t as select cost as Price from t",
    )
    .unwrap();
    assert_eq!(db.execute_one("describe t").unwrap().rows[0][4], Null);
    assert_eq!(
        db.execute_one("select column_name, column_type from (describe copy_t)")
            .unwrap()
            .rows,
        [vec![text("Price"), text("DOUBLE")]]
    );
    assert_eq!(
        db.execute_one("select name from (show tables) order by name limit 1")
            .unwrap()
            .rows,
        [vec![text("copy_t")]]
    );
}

#[test]
fn missing_relations_are_errors_not_empty_results() {
    let mut db = Session::default();
    db.execute("create table t(i int); drop table t").unwrap();
    assert!(
        db.execute_one("describe t")
            .unwrap_err()
            .contains("Table with name t does not exist")
    );
    assert!(db.execute_one("show tables limit 1").is_err());
    assert!(db.execute_one("describe").is_err());
}

#[test]
fn copied_columns_preserve_spelling_without_changing_bindings() {
    let mut db = Session::default();
    db.execute(
        "create table src(Mixed int, Other text);
                create table dst as select * from src;
                create table projected as select mixed, other as Renamed from dst;
                select MIXED, renamed from projected",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select column_name from (describe projected)")
            .unwrap()
            .rows,
        [vec![text("Mixed")], vec![text("Renamed")]]
    );
}

#[test]
fn defaults_remain_valid_expressions() {
    let mut db = Session::default();
    db.execute_one("create table src(n int default -(-1), b bool default true)")
        .unwrap();
    let rows = db.execute_one("describe src").unwrap().rows;
    let sql = format!(
        "create table dst(i int, n int default {}, b bool default {})",
        rows[0][4], rows[1][4]
    );
    db.execute_one(&sql).unwrap();
    db.execute_one("insert into dst(i) values (0)").unwrap();
    assert_eq!(
        db.execute_one("select n,b from dst").unwrap().rows,
        [vec![Value::Int(1), Value::Bool(true)]]
    );
}

#[test]
fn describes_setting_defaults_without_folding_them() {
    let mut db = Session::default();
    db.execute_one("create table t(a int default current_setting('threads'), b bool default current_setting('preserve_insertion_order'))").unwrap();
    let rows = db.execute_one("describe t").unwrap().rows;
    assert_eq!(rows[0][4], text("current_setting('threads')"));
    assert_eq!(
        rows[1][4],
        text("current_setting('preserve_insertion_order')")
    );
}

#[test]
fn describes_range_defaults_without_folding_them() {
    let mut db = Session::default();
    db.execute_one("create table t(a bool default 2 between 1 and 3, b bool default 4 not between 1 and 2 + 1)").unwrap();
    let rows = db.execute_one("describe t").unwrap().rows;
    assert_eq!(rows[0][4], text("(2 BETWEEN 1 AND 3)"));
    assert_eq!(rows[1][4], text("(NOT (4 BETWEEN 1 AND (2 + 1)))"));
}

#[test]
fn duckdb_columns_uses_visible_declarations_and_one_based_positions() {
    let mut db = Session::default();
    let mut other = db.connect();
    let sql = "select c.column_name, c.column_index, c.data_type from duckdb_columns() c
               where c.table_name = 'Odd.Name' order by column_index";
    let empty = db.execute_one(sql).unwrap();
    assert_eq!(empty.names, ["column_name", "column_index", "data_type"]);
    assert!(empty.rows.is_empty());
    db.execute(
        r#"create table "Odd.Name" ("ItemId" integer, f real, d double);
           create table duckdb_columns (i int);
           begin; alter table "Odd.Name" drop column f"#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one(sql).unwrap().rows,
        [
            vec![text("ItemId"), Value::Int(1), text("INTEGER")],
            vec![text("d"), Value::Int(2), text("DOUBLE")],
        ]
    );
    let committed = other.execute_one(sql).unwrap().rows;
    assert_eq!(committed[1], [text("f"), Value::Int(2), text("FLOAT")]);
    db.execute_one("rollback").unwrap();
    assert_eq!(db.execute_one(sql).unwrap().rows, committed);
    assert!(db.execute_one("select i from duckdb_columns").is_ok());
    assert!(db.execute_one("select * from duckdb_columns(1)").is_err());
}

#[test]
fn duckdb_columns_sees_catalog_tables_not_shadowing_ctes() {
    let mut db = Session::default();
    db.execute_one("create table t(i double)").unwrap();
    let out = db
        .execute_one(
            "with t(x) as (values (1))
         select column_name, data_type from t cross join duckdb_columns() where table_name = 't'",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![text("i"), text("DOUBLE")]]);
}

#[test]
fn duckdb_columns_reports_types_of_empty_query_results() {
    let mut db = Session::default();
    db.execute_one("create table metadata as select column_index as Pos, data_type as Ty from duckdb_columns() where false").unwrap();
    let out = db
        .execute_one(
            "select column_name, data_type from duckdb_columns() where table_name = 'metadata'",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![text("Pos"), text("INTEGER")],
            vec![text("Ty"), text("VARCHAR")],
        ]
    );
}

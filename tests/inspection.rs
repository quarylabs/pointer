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
fn table_info_exposes_typed_constraints_defaults_and_current_names() {
    use Value::{Bool, Int};
    let mut db = Session::default();
    db.execute(
        "create table T(Id integer, Code bigint, Label varchar unique default 'tea',
                Flag boolean not null default true, primary key(Id, Code))",
    )
    .unwrap();
    let info = db
        .execute_one("from pragma_table_info('memory.main.T')")
        .unwrap();
    assert_eq!(
        info.names,
        ["cid", "name", "type", "notnull", "dflt_value", "pk"]
    );
    assert_eq!(
        info.rows,
        [
            vec![
                Int(0),
                text("Id"),
                text("INTEGER"),
                Bool(true),
                Null,
                Bool(true)
            ],
            vec![
                Int(1),
                text("Code"),
                text("BIGINT"),
                Bool(true),
                Null,
                Bool(true)
            ],
            vec![
                Int(2),
                text("Label"),
                text("VARCHAR"),
                Bool(false),
                text("'tea'"),
                Bool(false)
            ],
            vec![
                Int(3),
                text("Flag"),
                text("BOOLEAN"),
                Bool(true),
                text("true"),
                Bool(false)
            ],
        ]
    );
    for sql in [
        "pragma table_info(t)",
        "pragma table_info='main.T'",
        "from pragma_table_info(main.t)",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, info.rows);
    }
    db.execute(
        "prepare p as select name from pragma_table_info('T') where pk order by name;
                begin; alter table T rename column Id to NewId",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("execute p").unwrap().rows,
        [vec![text("Code")], vec![text("NewId")]]
    );
    db.execute("rollback; drop table t").unwrap();
    assert!(db.execute_one("execute p").is_err());
    db.execute("create table t(Other integer primary key)")
        .unwrap();
    assert_eq!(
        db.execute_one("execute p").unwrap().rows,
        [vec![text("Other")]]
    );
}

#[test]
fn table_info_binds_view_schema_not_rows_or_ctes() {
    let mut db = Session::default();
    db.execute(
        "create table t(Id int primary key default 1);
                create view v(Alias) as select Id from t, range(10000001);
                create view meta as select * from pragma_table_info('v')",
    )
    .unwrap();
    let result = db
        .execute_one(
            "with v as (select 1 as shadow)
        select p.* from pragma_table_info('v') p",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Value::Int(0),
            text("Alias"),
            text("INTEGER"),
            Value::Bool(false),
            Null,
            Value::Bool(false)
        ]]
    );
    assert_eq!(
        db.execute_one("select type from pragma_table_info('meta')")
            .unwrap()
            .rows,
        [
            "INTEGER", "VARCHAR", "VARCHAR", "BOOLEAN", "VARCHAR", "BOOLEAN"
        ]
        .map(|ty| vec![text(ty)])
    );
    assert!(
        db.execute_one("create or replace view v as from pragma_table_info('meta')")
            .is_err()
    );
}

#[test]
fn table_info_respects_qualified_names_and_rejects_invalid_arguments() {
    let mut db = Session::default();
    db.execute(r#"create table "quo""ted.name"(x int default 1+3)"#)
        .unwrap();
    assert_eq!(
        db.execute_one(
            r#"select pragma_table_info.dflt_value from pragma_table_info('main."quo""ted.name"')"#
        )
        .unwrap()
        .rows,
        [vec![text("(1 + 3)")]]
    );
    for arg in [
        "",
        "1",
        "NULL",
        "'a', 'b'",
        "'missing'",
        "'unknown.t'",
        "'main..t'",
        "'\"abc'",
        "'a\"b\"'",
        "'\"abc\"x'",
        "'\"\"'",
    ] {
        assert!(
            db.execute_one(&format!("from pragma_table_info({arg})"))
                .is_err(),
            "{arg}"
        );
    }
}

#[test]
fn table_info_rejects_subqueries_in_both_forms() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    for prefix in ["pragma table_info", "from pragma_table_info"] {
        let sql = format!("{prefix}(if(1 in (select 1), 't', 'missing'))");
        assert!(
            db.execute_one(&sql)
                .unwrap_err()
                .contains("cannot contain subqueries")
        );
    }
}

#[test]
fn inspection_dependencies_include_computed_names_on_view_rename() {
    let mut db = Session::default();
    db.execute(
        "create table t(x int);
        create view v as from pragma_table_info(cast('main.t' as varchar));
        drop table t",
    )
    .unwrap();
    assert!(
        db.execute_one("alter view v rename to t")
            .unwrap_err()
            .contains("recursive view")
    );
    db.execute(
        "create table t(y int);
        set variable target = 't';
        create view dynamic_view as from pragma_table_info(getvariable('target'));
        alter view dynamic_view rename to other_view",
    )
    .unwrap();
}

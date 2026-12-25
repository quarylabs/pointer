use pointer::Session;

fn cells(db: &mut Session, sql: &str) -> Vec<String> {
    db.execute_one(sql)
        .unwrap()
        .rows
        .into_iter()
        .flatten()
        .map(|v| v.to_string())
        .collect()
}

#[test]
fn aliases_bind_per_statement_and_keep_the_underlying_type() {
    let mut db = Session::default();
    db.execute(
        "create type amount as int;
                create type qty as AMOUNT;
                create type if not exists qty as boolean;
                create table items (n qty default 2);
                insert into items values ('3');
                drop type amount;
                create type amount as varchar;
                alter table items add column s amount default '42'",
    )
    .unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select n + cast('4' as qty), s::qty + 1 from items"
        ),
        ["7", "43"]
    );
    db.execute("alter table items alter s type qty; drop type qty")
        .unwrap();
    assert_eq!(cells(&mut db, "select n + s from items"), ["45"]);
    assert!(db.execute_one("select 1::qty").is_err());
}

#[test]
fn enum_aliases_preserve_label_validation_and_order() {
    let mut db = Session::default();
    db.execute(
        "create type priority as enum('z','a');
                create type level_name as priority;
                drop type priority;
                create type priority as int",
    )
    .unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select 'z'::level_name < 'a'::level_name, try_cast('bad' as level_name), '5'::priority + 1"
        ),
        ["true", "NULL", "6"]
    );
    assert!(db.execute_one("select 'bad'::level_name").is_err());
}

#[test]
fn unresolved_types_do_not_publish_or_poison_the_catalog() {
    let mut db = Session::default();
    for sql in [
        "create type bad as bad",
        "create type bad as missing",
        "select try_cast(null as missing)",
        "create table t(a missing)",
        "create type int as varchar",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    db.execute("create type bad as int; create table t(a bad); begin; create type tmp as bad")
        .unwrap();
    assert!(db.execute_one("select null::unknown_alias").is_err());
    db.execute_one("rollback").unwrap();
    assert!(db.execute_one("select 1::tmp").is_err());
    assert_eq!(cells(&mut db, "select '2'::bad + 1"), ["3"]);
}

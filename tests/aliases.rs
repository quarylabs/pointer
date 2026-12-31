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
                create type label as varchar;
                alter table items add column s label default '42'",
    )
    .unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select n + cast('4' as qty), s::qty + 1 from items"
        ),
        ["7", "43"]
    );
    db.execute("alter table items alter s type qty; drop type qty; drop type amount; create type amount as varchar")
        .unwrap();
    assert_eq!(cells(&mut db, "select n + s from items"), ["45"]);
    assert!(db.execute_one("select 1::qty").is_err());
}

#[test]
fn enum_aliases_preserve_label_validation_and_order() {
    let mut db = Session::default();
    db.execute(
        "create type priority as enum('z','a');
                create type level_name as priority",
    )
    .unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select 'z'::level_name < 'a'::level_name, try_cast('bad' as level_name)"
        ),
        ["true", "NULL"]
    );
    assert!(db.execute_one("select 'bad'::level_name").is_err());
    assert!(
        db.execute_one("drop type priority")
            .unwrap_err()
            .contains("depends on type")
    );
}

#[test]
fn resolved_aliases_prune_unused_scalar_branches() {
    let mut db = Session::default();
    db.execute(
        "create type flag as boolean; create type amount as int;
                create type code as enum ('a','b'); create type tag as code;
                prepare p as select if(true::flag, ?, (select i from range(2) t(i)))",
    )
    .unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select if(true::flag, 1, (select i from range(2) t(i))),
        case 'a'::tag when 'a' then 2 else (select i from range(2) t(i)) end,
        coalesce(3::amount, (select 2147483647+1)),
        coalesce(4, (select 2147483647+1), 1::amount)"
        ),
        ["1", "2", "3", "4"]
    );
    assert_eq!(cells(&mut db, "execute p(42)"), ["42"]);
    assert!(
        db.execute_one("select if(true::flag, 1, (select missing))")
            .unwrap_err()
            .contains("unknown column")
    );
    assert!(
        db.execute_one("select if(false::flag, 1, (select i from range(2) t(i)))")
            .unwrap_err()
            .contains("More than one row")
    );
}

#[test]
fn named_defaults_survive_literal_folding_and_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute("create type byte_num as tinyint; create type code as enum ('1','2');
        create type tag as code; create table t(id int, i byte_num default 1::byte_num, c tag default '2'::tag)").unwrap();
    let mut db = db.restart().unwrap();
    db.execute("insert into t(id) values (42)").unwrap();
    assert_eq!(
        cells(&mut db, "select i,c,c::byte_num from t"),
        ["1", "2", "2"]
    );
}

#[test]
fn alias_dependencies_survive_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create type amount as int; create type qty as amount;
                create table t(v qty); insert into t values (3)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    for name in ["amount", "qty"] {
        assert!(
            db.execute_one(&format!("drop type if exists {name}"))
                .unwrap_err()
                .contains("depends on type")
        );
    }
    assert_eq!(cells(&mut db, "select v + '4'::qty from t"), ["7"]);
    db.execute("drop table t; drop type qty; drop type amount")
        .unwrap();
}

#[test]
fn concurrent_alias_creation_cannot_reference_a_replaced_type() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create type amount as int; begin; create type qty as amount")
        .unwrap();
    b.execute("drop type amount; create type amount as int")
        .unwrap();
    assert!(a.execute_one("commit").is_err());
    a.execute("begin; drop type amount").unwrap();
    b.execute_one("create type qty as amount").unwrap();
    assert!(a.execute_one("commit").is_err());
    assert_eq!(cells(&mut b, "select '2'::qty + 1"), ["3"]);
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

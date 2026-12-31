use pointer::{Session, Value};

fn check(db: &mut Session, name: &str, mode: &str) {
    let out = db
        .execute_one("select current_setting('preserve_identifier_case') as MiX")
        .unwrap();
    assert_eq!(out.names, [name]);
    assert_eq!(out.rows, [vec![Value::Text(mode.into())]]);
}

#[test]
fn modes_apply_to_new_declarations_not_lookup_keys_or_existing_names() {
    let mut db = Session::default();
    check(&mut db, "MiX", "preserve_case");
    let batch = db
        .execute(
            r#"
        set preserve_identifier_case to 'UpperCase';
        create table MyTable(MiX int, "QuotedCol" int, `OtherName` varchar);
        insert into mytable values (1, 2, 'MyString');
        show tables;
        set preserve_identifier_case=false;
        select mix, quotedcol, OtherName as MyAlias from MYTABLE;
        alter table MyTable rename column MiX to NewName;
        reset preserve_identifier_case;
        select * from "mytable";
    "#,
        )
        .unwrap();
    assert_eq!(batch[3].rows, [vec![Value::Text("MYTABLE".into())]]);
    assert_eq!(batch[5].names, ["MIX", "QuotedCol", "myalias"]);
    assert_eq!(batch[5].rows[0][2], Value::Text("MyString".into()));
    assert_eq!(batch[8].names, ["newname", "QuotedCol", "OtherName"]);
    check(&mut db, "MiX", "preserve_case");
}

#[test]
fn quoted_aliases_literals_and_selector_patterns_are_unchanged() {
    let mut db = Session::default();
    db.execute_one("pragma preserve_identifier_case='uppercase'")
        .unwrap();
    let out = db
        .execute_one(r#"select 1 as äBc, 2 as "Mi""X", 'VaL' as `BackTick`, 3 as 'MyAlias'"#)
        .unwrap();
    assert_eq!(out.names, ["äBC", "Mi\"X", "BackTick", "MyAlias"]);
    assert_eq!(out.rows[0][2], Value::Text("VaL".into()));
    let out = db
        .execute_one(r#"select columns('^Mi') from (select 1 as Mixed, 2 as "MixedTwo")"#)
        .unwrap();
    assert_eq!(out.names, ["MixedTwo"]);
}

#[test]
fn legacy_values_validation_and_connection_scopes() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute_one("set global preserve_identifier_case='UpperCase'")
        .unwrap();
    check(&mut b, "MIX", "UpperCase");
    for value in ["true", "1", "'t'", "'Y'", "'yes'", "on"] {
        a.execute_one(&format!("set session preserve_identifier_case={value}"))
            .unwrap();
        check(&mut a, "MiX", "preserve_case");
    }
    for value in ["false", "0", "'F'", "'n'", "'no'", "off"] {
        a.execute_one(&format!("set preserve_identifier_case={value}"))
            .unwrap();
        check(&mut a, "mix", "lowercase");
    }
    for value in ["NULL", "2", "'yesnt'", "'true '", "'bogus'"] {
        let err = a
            .execute_one(&format!("set preserve_identifier_case={value}"))
            .unwrap_err();
        assert!(err.contains(if value == "NULL" {
            "cannot be NULL"
        } else {
            "expected one of: preserve_case, lowercase, uppercase"
        }));
        check(&mut a, "mix", "lowercase");
    }
    check(&mut b, "MIX", "UpperCase");
    a.execute_one("set preserve_identifier_case=default")
        .unwrap();
    check(&mut a, "MIX", "UpperCase");
    b.execute_one("reset global preserve_identifier_case")
        .unwrap();
    check(&mut a, "MiX", "preserve_case");
}

#[test]
fn prepared_names_survive_later_settings_and_batches_validate_first() {
    let mut db = Session::default();
    assert!(
        db.execute("set preserve_identifier_case=false; select (")
            .is_err()
    );
    assert!(
        db.execute_one("set preserve_identifier_case=false; select 1")
            .is_err()
    );
    check(&mut db, "MiX", "preserve_case");
    let result = db
        .execute(
            "set variable mode='uppercase';
        set preserve_identifier_case=getvariable('mode');
        prepare p as select current_setting('preserve_identifier_case') as MiX;
        set preserve_identifier_case='lowercase';execute p",
        )
        .unwrap();
    assert_eq!(result[4].names, ["MIX"]);
    assert_eq!(result[4].rows, [vec![Value::Text("lowercase".into())]]);
}

#[test]
fn derived_ctas_keeps_declarations_for_later_case_sensitive_selectors() {
    let mut db = Session::default();
    db.execute(
        r#"set preserve_identifier_case='uppercase';
        create table t as select * from (select 1 as MiX, 2 as "Quoted");
        reset preserve_identifier_case"#,
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().names,
        ["MIX", "Quoted"]
    );
    assert_eq!(
        db.execute_one("select columns('^MIX$') from t")
            .unwrap()
            .rows,
        [vec![Value::Int(1)]]
    );
    assert!(
        db.execute_one("create table bad as select 1 as a, 2 as A from (select 1)")
            .is_err()
    );
}

use pointer::{Session, Value::*};

#[test]
fn overlay_counts_unicode_scalars_and_clamps_each_boundary() {
    let mut db = Session::default();
    for (args, expected) in [
        ("'a日本éz' placing '🌍ø' from 2", "a🌍øéz"),
        ("'a日本éz', '🌍ø', 2, -7", "a🌍øéz"),
        ("'éx' placing '!' from 2 for 1", "e!x"),
        ("'日🌍', 'é', 2, 0", "日é🌍"),
        ("'a日本' placing 'é' from '2' for '1'", "aé本"),
        ("'abc', 'x', '2', '1'", "axc"),
        ("'abc' placing 'XY' from 0 for 2", "XYbc"),
        ("'abc', 'XY', -1, 2", "XYabc"),
        ("'abc', '', 2, 9223372036854775807", "a"),
        ("'abc', '🌍', 9223372036854775807", "abc🌍"),
        ("'', 'é', 1", "é"),
    ] {
        let result = db.execute_one(&format!("select overlay({args})")).unwrap();
        assert_eq!(result.rows, [vec![Text(expected.into())]], "{args}");
    }
}

#[test]
fn overlay_binds_all_arguments_and_propagates_nulls() {
    let mut db = Session::default();
    db.execute(
        "create table t(s varchar, r varchar, p bigint, n integer);
        insert into t values ('αβγ', 'X', 2, 1), ('abc', 'Y', 2, null)",
    )
    .unwrap();
    let result = db
        .execute_one("select overlay(s placing r from p for n) from t")
        .unwrap();
    assert_eq!(result.rows, [vec![Text("αXγ".into())], vec![Null]]);
    let result = db
        .execute_one(
            "select overlay(null,'x',1), overlay('x',null,1),
        overlay('x','z',null), overlay('x','z',1,null::bigint)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Null; 4]]);
    for invalid in [
        "select overlay('abc','x')",
        "select overlay('abc','x',1,2,3)",
        "select overlay('abc' placing 'x', 1)",
        r#"select "overlay"('abc' placing 'x' from 2)"#,
        "select overlay(s,r,p,r) from t where false",
        "select overlay('abc','x',2::hugeint)",
        "select overlay('abc','x',1,'2'::varchar)",
        "select overlay(s,r,p,missing) from t",
        "select overlay(repeat('x',16777216),'!',1,0)",
    ] {
        assert!(db.execute_one(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn overlay_default_preserves_duckdb_expression() {
    let mut db = Session::default();
    db.execute("create table t(s varchar default overlay('abc' placing 'x' from 2))")
        .unwrap();
    let default = &db.execute_one("describe t").unwrap().rows[0][4];
    assert_eq!(default, &Text("\"overlay\"('abc', 'x', 2)".into()));
    db.execute(&format!(
        "create table copy_t(i int, s varchar default {default}); insert into copy_t(i) values (1)"
    ))
    .unwrap();
    assert_eq!(
        db.execute_one("select s from copy_t").unwrap().rows,
        [vec![Text("axc".into())]]
    );
}

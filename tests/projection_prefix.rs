use pointer::Session;

#[test]
fn prefix_aliases_use_the_same_binding_as_suffixes() {
    let mut db = Session::default();
    for (prefix, suffix) in [
        (
            "select n: count(*) filter (where i > 0) from range(3) t(i)",
            "select count(*) filter (where i > 0) as n from range(3) t(i)",
        ),
        (
            "select j: 42, 42 as j2, 42 j3",
            "select 42 as j, 42 as j2, 42 j3",
        ),
        (
            "select j from (select j: * from (select x: (select 42)) t) d",
            "select j from (select x as j from (select (select 42) as x) t) d",
        ),
        (
            "select small: x < 2 from range(3) t(x) order by small",
            "select x < 2 as small from range(3) t(x) order by small",
        ),
        (
            r#"select "hel lo" from (select "hel lo": 42::int) d"#,
            r#"select "hel lo" from (select 42::int as "hel lo") d"#,
        ),
        (
            r#"select distinct "select": 1 + 2 * 3"#,
            r#"select distinct 1 + 2 * 3 as "select""#,
        ),
        (
            "from range(3) t(i) select count: count(*), total: sum(i)",
            "from range(3) t(i) select count(*) as count, sum(i) as total",
        ),
        (
            "select n: row_number() over (order by i) from range(2) t(i) qualify n = 1",
            "select row_number() over (order by i) as n from range(2) t(i) qualify n = 1",
        ),
    ] {
        let result = db.execute_one(prefix).unwrap();
        let expected = db.execute_one(suffix).unwrap();
        assert_eq!(result.names, expected.names, "{prefix}");
        assert_eq!(result.rows, expected.rows, "{prefix}");
    }
}

#[test]
fn prefix_names_every_expanded_star_column() {
    let mut db = Session::default();
    db.execute_one("create table t as select 1 as a, 2 as b")
        .unwrap();
    for sql in ["select j: * from t", "select j: t.* from t"] {
        let result = db.execute_one(sql).unwrap();
        assert_eq!(result.names, ["j", "j"]);
        assert_eq!(
            result.rows,
            db.execute_one("select a,b from t").unwrap().rows
        );
    }
}

#[test]
fn prefixes_require_one_identifier_and_one_projection() {
    for sql in [
        "select 'j': 42",
        "select 1: 42",
        "select from: 42",
        "select left: 42",
        "select j:",
        "select j: k: 42",
        "select j: 42 as k",
        "select j: 42 k",
        "select j: count(*) as k",
        "select (j: 42)",
        "select abs(j: -1)",
        "select 1 where j: true",
        "select 1 order by j: 1",
        "values (j: 42)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

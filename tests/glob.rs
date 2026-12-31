use pointer::{Session, Value::*};

#[test]
fn implicit_glob_alias_at_projection_boundaries() {
    let mut db = Session::default();
    for sql in [
        "select 'a' glob",
        "select 'a' glob;",
        "select 'a' glob, 1",
        "select 'a' glob from range(1)",
        "select 'a' glob order by 1",
        "select 'a' glob qualify row_number() over () = 1",
        "select * from (select 'a' glob) t",
    ] {
        let result = db.execute_one(sql).unwrap();
        assert_eq!(result.names[0], "glob", "{sql}");
        assert_eq!(result.rows[0][0], Text("a".into()), "{sql}");
    }
    let result = db
        .execute_one("select 'abc' glob view from (select 'a*' as view) t")
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true)]]);
}

#[test]
fn unicode_classes_and_escapes() {
    let result = Session::default()
        .execute_one(
            r"select '🦆é' glob '?[a-ö]', 'é' glob '??', 'é' glob '??',
            '🦆' glob '[!a-z0-9]', ']-' glob '[]][-]', ']' glob '[!]]',
            '*?\' glob '\*\?\\', 'a/b' glob 'a*b', 'A' glob 'a', 'abc' glob 'b'",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(false),
        ]]
    );
}

#[test]
fn malformed_patterns_never_match() {
    for pattern in ["[", "[x", "[x-", "[]", "[!]", "*[", "*\\", "\\"] {
        let sql = format!("select 'x' glob '{pattern}'");
        let result = Session::default().execute_one(&sql).unwrap();
        assert_eq!(result.rows, [vec![Bool(false)]], "{pattern}");
    }
}

#[test]
fn stars_and_precedence() {
    let result = Session::default()
        .execute_one(
            r"select '' glob '', '' glob '***', '' glob '?',
            true = 'a' || 'bc' GlOb 'a' || '*c' and 'x' glob '?' = true,
            '🦆ba🦆bc' glob '*🦆[ab]?', 'ab*' glob '*\*',
            repeat('a', 100) || 'c' glob repeat('*a', 35) || 'b'",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(true),
            Bool(true),
            Bool(false),
        ]]
    );
}

#[test]
fn row_patterns_nulls_and_binding() {
    let mut db = Session::default();
    db.execute_one("create table t(s string, p string)")
        .unwrap();
    assert!(db.execute_one("select 1 glob p from t").is_err());
    assert!(db.execute_one("select s glob 2 from t").is_err());
    db.execute_one("insert into t values ('abc', 'a*'), ('abc', 'b*'), (null, '*'), ('x', null)")
        .unwrap();
    let result = db.execute_one("select s glob p from t").unwrap();
    assert_eq!(
        result.rows,
        [vec![Bool(true)], vec![Bool(false)], vec![Null], vec![Null]]
    );
    let result = db.execute_one("select s from t where s glob p").unwrap();
    assert_eq!(result.rows, [vec![Text("abc".into())]]);
}

#[test]
fn describe_keeps_glob_default_expression() {
    let mut db = Session::default();
    db.execute_one("create table t(b boolean default ('🦆' glob '?'))")
        .unwrap();
    let result = db.execute_one("describe t").unwrap();
    assert_eq!(result.rows[0][4], Text("('🦆' ~~~ '?')".into()));
    let default = &result.rows[0][4];
    db.execute_one(&format!(
        "create table copy_t(i int, b boolean default {default})"
    ))
    .unwrap();
    db.execute_one("insert into copy_t(i) values (1)").unwrap();
    let result = db.execute_one("select b from copy_t").unwrap();
    assert_eq!(result.rows, [vec![Bool(true)]]);
}

#[test]
fn glob_closes_predicates_but_allows_grouping_and_truth_tests() {
    let mut db = Session::default();
    for expr in [
        "'a' glob 'a' in (true)",
        "'a' ~~~ 'a' in (true)",
        "'a' is null::varchar glob 'false'",
        "'a' glob 'a' glob 'a'",
    ] {
        let err = db.execute_one(&format!("select {expr}")).unwrap_err();
        assert!(err.starts_with("Parser Error:"), "{expr}: {err}");
    }
    let result = db
        .execute_one(
            "select ('a' glob 'a') in (true), 'a' glob '?' is true,
            position('x' in '🦆x') = 2 and 'ax' glob 'a' || '?'",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true); 3]]);
}

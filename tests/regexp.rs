use pointer::{Session, Value};

fn row(sql: &str) -> Vec<Value> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows.into_iter().next().unwrap()
}

#[test]
fn matches_and_full_match() {
    use Value::{Bool, Null};
    assert_eq!(
        row(
            r"SELECT regexp_matches('abc', 'b'), regexp_full_match('abc', 'a|abc'),
        regexp_full_match('abc', 'a|bc'), regexp_matches('a.b', 'A.', 'il'),
        regexp_matches('abc', 'A', 'ic'), regexp_matches('é', '\w'),
        regexp_matches('🦆', '\x{1F986}'), regexp_matches('a', NULL), NOT regexp_matches(NULL,'')"
        ),
        [
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(false),
            Bool(false),
            Bool(true),
            Null,
            Null
        ]
    );
    assert_eq!(
        row(r"SELECT regexp_full_match('a
b','a.b','s'), regexp_matches('a
b','a.b','sn'),
        regexp_matches('x', ' x ', 'l'), regexp_matches('cat', '\bcat\b')"),
        [Bool(true), Bool(false), Bool(false), Bool(true)]
    );
}

#[test]
fn extraction_groups() {
    use Value::{Null, Text};
    assert_eq!(
        row(r"SELECT regexp_extract('foobarbaz','b..'),
        regexp_extract('héllo-café','(.*)-(.*)',1+1),
        regexp_extract('abc','B','i'), regexp_extract('abc','z','k'),
        regexp_extract('abc','(z)?a',1,'k'), regexp_extract('abc','a',1),
        regexp_extract('abc','a',NULL), regexp_extract(NULL,'a')"),
        [
            Text("bar".into()),
            Text("café".into()),
            Text("b".into()),
            Text("abc".into()),
            Text(String::new()),
            Text(String::new()),
            Text(String::new()),
            Null
        ]
    );
}

#[test]
fn extract_all_preserves_empty_and_unmatched_groups() {
    let values = row(
        r"SELECT regexp_extract_all('é中',''), regexp_extract_all('axb','x*'),
        regexp_extract_all('ab','(a)?',1), regexp_extract_all('aa','^a'),
        regexp_extract_all('abc','x',9), regexp_extract_all('abc','.',-1),
        regexp_extract_all('a','.',NULL)",
    );
    assert_eq!(
        values.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            "['', '', '']",
            "['', x, '', '']",
            "[a, NULL, NULL]",
            "[a]",
            "[]",
            "[]",
            "NULL"
        ]
    );
}

#[test]
fn replacement_syntax_and_modes() {
    use Value::{Null, Text};
    assert_eq!(
        row(r"SELECT regexp_replace('a1a2','a(\d)','\1$1\\'),
        regexp_replace('a1A2','a(\d)','\0-\1','ig'),
        regexp_replace('é','',':','g'), regexp_replace('abc','.*','x','g'),
        regexp_replace('abc','(x)?b','\1!'), regexp_replace('abc','.',NULL)"),
        [
            Text(r"1$1\a2".into()),
            Text("a1-1A2-2".into()),
            Text(":é:".into()),
            Text("x".into()),
            Text("a!c".into()),
            Null
        ]
    );
}

#[test]
fn row_patterns_and_filter() {
    let mut db = Session::default();
    db.execute(
        "CREATE TABLE t(s STRING, p VARCHAR, r VARCHAR);
        INSERT INTO t VALUES ('aba','a','x'), ('abc','b','y'), (NULL,'.','z'), ('z',NULL,'u')",
    )
    .unwrap();
    let out = db
        .execute_one(
            "SELECT regexp_replace(s,p,r,'g'),regexp_extract(s,p)
        FROM t WHERE NOT regexp_full_match(s,p) AND regexp_matches(s,p)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        vec![
            vec![Value::Text("xbx".into()), Value::Text("a".into())],
            vec![Value::Text("ayc".into()), Value::Text("b".into())]
        ]
    );
    assert!(
        db.execute_one("SELECT regexp_matches(s,p,r) FROM t")
            .is_err()
    );
    db.execute_one("INSERT INTO t VALUES ('bad','(','x')")
        .unwrap();
    assert!(db.execute_one("SELECT regexp_extract(s,p) FROM t").is_err());
}

#[test]
fn escaping() {
    assert_eq!(
        row(
            r"SELECT regexp_escape('https://a.b c_é'), regexp_full_match('a+b',regexp_escape('a+b'))"
        ),
        [
            Value::Text(r"https\:\/\/a\.b\ c_é".into()),
            Value::Bool(true)
        ]
    );
}

#[test]
fn rejects_invalid_arguments() {
    for sql in [
        r"SELECT regexp_matches('a','*')",
        r"SELECT regexp_matches('aa','(a)\1')",
        "SELECT regexp_full_match('abc',')|(')",
        "SELECT regexp_matches('a','a','g')",
        "SELECT regexp_matches('a','a',NULL)",
        "SELECT regexp_extract('a','a',-1)",
        "SELECT regexp_extract('a','a',10)",
        "SELECT regexp_extract_all('a','a',1)",
        "SELECT regexp_replace('a','a','x','k')",
        r"SELECT regexp_replace('abc','(a)','\2','g')",
        r"SELECT regexp_replace('a','a','\')",
        r"SELECT regexp_replace('a','a','\x')",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn re2_literals_are_not_rust_operators() {
    assert_eq!(
        row("SELECT regexp_full_match('<tag>', regexp_escape('<tag>')),
        regexp_full_match('tag', regexp_escape('<tag>')),
        regexp_full_match('a&_1', '[[:alnum:]&&_0-9]+')"),
        [Value::Bool(true), Value::Bool(false), Value::Bool(true)]
    );
}

#[test]
fn later_pattern_error_does_not_undo_commit() {
    let mut db = Session::default();
    db.execute("CREATE TABLE t(i INT); BEGIN; INSERT INTO t VALUES (42)")
        .unwrap();
    assert!(
        db.execute("COMMIT; SELECT regexp_matches('a', '(')")
            .is_err()
    );
    assert_eq!(
        db.connect().execute_one("SELECT i FROM t").unwrap().rows,
        [vec![Value::Int(42)]]
    );
}

#[test]
fn null_argument_skips_dynamic_pattern() {
    let mut db = Session::default();
    db.execute("CREATE TABLE t(p VARCHAR, r VARCHAR, g INT); INSERT INTO t VALUES ('(',NULL,NULL)")
        .unwrap();
    assert_eq!(
        db.execute_one("SELECT regexp_replace('a',p,r),regexp_extract_all('a',p,g) FROM t")
            .unwrap()
            .rows,
        [vec![Value::Null, Value::Null]]
    );
}

#[test]
fn values_validates_literal_patterns_before_nulls() {
    let mut db = Session::default();
    db.execute_one("CREATE TABLE t(b BOOLEAN)").unwrap();
    assert!(
        db.execute_one("INSERT INTO t VALUES (regexp_matches(NULL,'('))")
            .is_err()
    );
    assert!(db.execute_one("SELECT * FROM t").unwrap().rows.is_empty());
}

#[test]
fn describe_preserves_regex_default_arguments() {
    let mut db = Session::default();
    db.execute_one("CREATE TABLE t(s VARCHAR DEFAULT regexp_extract('A', '(a)', 1, 'i'))")
        .unwrap();
    assert_eq!(
        db.execute_one("DESCRIBE t").unwrap().rows[0][4],
        Value::Text("regexp_extract('A', '(a)', 1, 'i')".into())
    );
}

#[test]
fn try_cast_preserves_constant_capture_indices() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select regexp_extract('abc','(a)',try_cast('1' as integer))")
            .unwrap()
            .rows,
        [vec![Value::Text("a".into())]]
    );
    assert!(
        db.execute_one(
            "select regexp_extract('abc','(a)',try_cast(i as integer)) from range(2) t(i)"
        )
        .is_err()
    );
}

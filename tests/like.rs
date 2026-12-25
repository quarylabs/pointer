use pointer::{Session, Value, Value::*};

fn check(expr: &str, expected: Value) {
    let out = Session::default()
        .execute_one(&format!("SELECT {expr}"))
        .unwrap();
    assert_eq!(out.rows, [vec![expected]], "{expr}");
}

#[test]
fn whole_strings_and_unicode_scalars() {
    for expr in [
        "'' LIKE ''",
        "'' LIKE '%%'",
        "'ababac' LIKE '%%%abac'",
        "'abzzzabxxc' LIKE '%ab__c'",
        "'🦆a票' LIKE '_a_'",
        "'a\nb' LIKE 'a_b'",
        "'a\0B' ILIKE 'A\0b'",
        "'İÜKΣ' ILIKE 'iükσ'",
        "'ΣΟΣ' ILIKE 'σοσ'",
        "'a.b' LIKE 'a.b'",
        r"'a\b' LIKE 'a\_'",
    ] {
        check(expr, Bool(true));
    }
    for expr in [
        "'' LIKE '_'",
        "'abc' LIKE 'ab'",
        "'abc' LIKE 'bc'",
        "'abc' LIKE 'a.c'",
        "'🦆' LIKE '__'",
        "'A' LIKE 'a'",
        "'straße' ILIKE 'STRASSE'",
        "'a\0B' ILIKE 'a\0c'",
    ] {
        check(expr, Bool(false));
    }
}

#[test]
fn negation_aliases_precedence_and_nulls() {
    for expr in [
        "'a' ~~ '_'",
        "'A' ~~* 'a'",
        "'A' !~~ 'a'",
        "'A' !~~* 'b'",
        "'A' NOT LIKE 'a' AND 'A' NOT ILIKE 'b'",
        "NOT 'a' LIKE 'b' AND 'a' ILIKE 'A'",
        "2 NOT BETWEEN 3 AND 4 AND 'x' NOT LIKE 'y'",
        "'a' LIKE 'b' OR regexp_matches('abc', '^a') AND 'abc' ILIKE 'A%'",
        "true = 'a' LIKE 'a'",
        "NULL NOT ILIKE '%' IS NULL",
    ] {
        check(expr, Bool(true));
    }
    for expr in [
        "NULL LIKE 'abc'",
        "'abc' NOT ILIKE NULL",
        "NOT NULL LIKE 'x'",
        "'abc' !~~ '%' ESCAPE NULL",
    ] {
        check(expr, Null);
    }
}

#[test]
fn escape_precedes_wildcards_and_can_be_disabled() {
    for expr in [
        "'a%c' ILIKE 'aX%C' ESCAPE 'x'",
        "'a_C' LIKE 'a!_C' ESCAPE '!'",
        "'a%z' LIKE '%!%_' ESCAPE '!'",
        "'a!' LIKE 'a!!' ESCAPE '!'",
        "'a%' LIKE 'a%%' ESCAPE '%'",
        "'_' LIKE '__' ESCAPE '_'",
        "'%' LIKE '\0%' ESCAPE '\0'",
        "'\0abc' LIKE '\0%' ESCAPE ''",
        "'x' !~~* '!_' ESCAPE '!'",
        "like_escape('ab', 'a!', '') = false",
        "ilike_escape('a%', 'A!%', '!')",
        "not_like_escape('ab', 'a!%', '!')",
        "not_ilike_escape('abc', 'X%', '')",
    ] {
        check(expr, Bool(true));
    }
    check("'a' LIKE 'a%%' ESCAPE '%'", Bool(false));
    check("'xyz' LIKE 'abc#' ESCAPE '#'", Bool(false));
}

#[test]
fn invalid_escapes_and_types_fail() {
    for (expr, message) in [
        ("'' LIKE '%' ESCAPE '%'", "must not end"),
        ("'a' NOT ILIKE 'A!' ESCAPE '!'", "must not end"),
        ("'a' LIKE 'a' ESCAPE 'xx'", "Invalid escape string"),
        ("'a' LIKE 'a' ESCAPE 'é'", "Invalid escape string"),
        ("'a' NOT !~~ 'b'", "already negated"),
        ("'a' ILIKE 42", "VARCHAR"),
        ("1 LIKE '%'", "VARCHAR"),
        ("'a' LIKE 'a' ESCAPE true", "VARCHAR"),
    ] {
        let err = Session::default()
            .execute_one(&format!("SELECT {expr}"))
            .unwrap_err();
        assert!(err.to_string().contains(message), "{expr}: {err}");
    }
}

#[test]
fn bind_patterns_and_escapes_per_row() {
    let mut db = Session::default();
    db.execute(
        "CREATE TABLE t(s STRING, p STRING, e STRING);
        INSERT INTO t VALUES ('A%', 'a!%', '!'), ('ab', 'a#_', '#'),
            ('aa', '_%', ''), ('xy', '%', NULL), (NULL, '%', '')",
    )
    .unwrap();
    let rows = db
        .execute_one("SELECT s FROM t WHERE s ILIKE p ESCAPE e ORDER BY s")
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Text("A%".into())], vec![Text("aa".into())]]);
    assert!(
        db.execute_one("SELECT s LIKE p ESCAPE e FROM t GROUP BY s")
            .is_err()
    );
    assert!(
        db.execute_one("SELECT s LIKE p ESCAPE missing FROM t")
            .is_err()
    );
}

#[test]
fn described_pattern_defaults_round_trip() {
    let mut db = Session::default();
    db.execute_one("create table t(b bool default 'a%' not ilike 'A!%' escape '!')")
        .unwrap();
    let out = db.execute_one("describe t").unwrap();
    let Text(sql) = &out.rows[0][4] else {
        panic!("missing default")
    };
    check(sql, Bool(false));
}

#[test]
fn prepared_patterns_filter_before_ranking() {
    let mut db = Session::default();
    db.execute(
        "prepare p as select id, rank() over (order by id)
                from (values (1,'ab'),(2,'A%'),(3,'a%')) t(id,s)
                where s ilike $1 escape $2 order by id",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("execute p('a!%', '!')").unwrap().rows,
        [vec![Int(2), Int(1)], vec![Int(3), Int(2)]]
    );
    assert_eq!(
        db.execute_one("execute p('a_', '')").unwrap().rows,
        [
            vec![Int(1), Int(1)],
            vec![Int(2), Int(2)],
            vec![Int(3), Int(3)]
        ]
    );
    assert!(
        db.execute_one("execute p(NULL, '!')")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn many_wildcards_do_not_recurse() {
    let input = "a".repeat(30_000);
    let pattern = "%a".repeat(30_000);
    check(&format!("'{input}' LIKE '{pattern}'"), Bool(true));
    check(&format!("'{input}' LIKE '{pattern}%b'"), Bool(false));
}

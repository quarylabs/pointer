use pointer::{
    Error, Session,
    Value::{self, *},
};

fn row(sql: &str) -> Vec<Value> {
    Session::default().execute_one(sql).unwrap().rows.remove(0)
}

fn strings<const N: usize>(values: [&str; N]) -> Vec<Value> {
    values.into_iter().map(|s| Text(s.into())).collect()
}

#[test]
fn restart_preserves_unicode_defaults() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute_one(
        "create table t(id int, s varchar default reverse(substring_grapheme('é🦆x',1,2)))",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute_one("insert into t(id) values (1)").unwrap();
    assert_eq!(
        db.execute_one("select s from t").unwrap().rows,
        [strings(["🦆é"])]
    );
}

#[test]
fn malformed_text_calls_reject_the_whole_batch_before_writes() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    assert!(
        db.execute("insert into t values (1); select lower('a','b')")
            .is_err()
    );
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
    assert!(matches!(
        db.execute_one_detailed("select 1; select reverse()"),
        Err(Error::Other(_))
    ));
}

#[test]
fn windows_clip_after_resolving_both_bounds() {
    assert_eq!(
        row(
            "select substring('🦆éx' from 0 for 3), substring('🦆éx' for 2),
        substring('🦆éx' from -2), substr('🦆éx',-1,-2), substr('abc',-5,3),
        substr('abc',5,-3), substr('abc',-7), substr('abc',0,-1)"
        ),
        strings(["🦆é", "🦆é", "éx", "🦆é", "a", "bc", "abc", ""])
    );
    assert_eq!(
        row(
            "select left('🦆éx',-1), right('🦆éx',-1), left('x',9223372036854775807),
        right('x',-9223372036854775808), substr('abc',4294967295,-4294967296)"
        ),
        strings(["🦆é", "éx", "x", "", "abc"])
    );
}

#[test]
fn graphemes_differ_from_scalars_and_bytes() {
    assert_eq!(row("select reverse('नक्ष')"), strings(["क्षन"]));
    assert_eq!(
        row(
            "select left('éx',1), left_grapheme('éx',1), right_grapheme('x🇳🇱',1),
        substring_grapheme('a👨‍👩‍👧‍👦b',-2,1), reverse('é🇳🇱x')"
        ),
        strings(["e", "é", "🇳🇱", "👨‍👩‍👧‍👦", "x🇳🇱é"])
    );
    assert_eq!(
        row("select length('é'),length_grapheme('é'),strlen('é'),ascii(chr(937))"),
        vec![BigInt(2), BigInt(1), BigInt(3), Int(937)]
    );
}

#[test]
fn inclusive_slices_are_not_substrings_or_list_extracts() {
    assert_eq!(
        row("select '🦆éx'[0], '🦆éx'[-2], '🦆éx'[:2], '🦆éx'[2:],
        array_slice('🦆éx',-4,-2), list_slice('abc',3,1), list_extract('abc',4)"),
        strings(["", "é", "🦆é", "éx", "🦆é", "", ""])
    );
    assert_eq!(
        row(
            "select [1,2][0], 'abc'[null], 'abc'[null:2], 'abc'[1:null], array_slice(null::varchar,1,2)"
        ),
        vec![Null; 5]
    );
}

#[test]
fn strict_nulls_and_variable_offsets() {
    let result = Session::default()
        .execute_one(
            "select substring(s from i for n), left(s,i), reverse(s), rpad(s,n,'é')
        from (values ('abc',2,1),('abc',null,null),(null,1,2)) t(s,i,n)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            strings(["b", "ab", "cba", "a"]),
            vec![Null, Null, Text("cba".into()), Null],
            vec![Null; 4]
        ]
    );
    assert_eq!(
        row("select substr('x',1,null), lpad('x',1,null), right(null,2), chr(null)"),
        vec![Null; 4]
    );
}

#[test]
fn padding_checks_size_before_allocating() {
    assert_eq!(
        row("select lpad('x',4,'é🦆'),rpad('x',4,'é🦆'),lpad('é🦆',1,''),rpad('x',-1,'')"),
        strings(["é🦆éx", "xé🦆é", "é", ""])
    );
    let mut db = Session::default();
    for sql in [
        "select lpad('',1,'')",
        "select rpad('x',2147483647,'x')",
        "select chr(55296)",
        "select reverse()",
        "select substring(1,2)",
        "select 'abc'[1:2:1]",
        "select right('x',9223372036854775808)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    for sql in [
        "select substr('x',-4294967297)",
        "select substring_grapheme('x',1,4294967296)",
        "select array_extract('x',9223372036854775807)",
        "select lpad('',1100000000,'😀')",
    ] {
        assert!(
            matches!(db.execute_one_detailed(sql), Err(Error::Range(_))),
            "{sql}"
        );
    }
}

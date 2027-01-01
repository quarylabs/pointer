use pointer::{
    Session,
    Value::{BigInt, Null},
};

#[test]
fn counts_scalar_values_without_normalization_or_transposition() {
    let out = Session::default()
        .execute_one(
            "SELECT levenshtein('kitten','sitting'), EDITDIST3('ab','ba'),
             levenshtein('é','e\u{301}'), editdist3('🦆','猫'), levenshtein('',''), editdist3(NULL,NULL)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            BigInt(3),
            BigInt(2),
            BigInt(2),
            BigInt(1),
            BigInt(0),
            Null
        ]]
    );
}

#[test]
fn compares_nullable_columns_and_literals_in_both_orders() {
    let mut db = Session::default();
    db.execute(
        "CREATE TABLE words(a VARCHAR,b VARCHAR);
        INSERT INTO words VALUES ('🦆猫',''), ('','é'), (NULL,'a'), ('b',NULL), ('abc','ac');",
    )
    .unwrap();
    let out = db.execute_one(
        "SELECT levenshtein(a,b), editdist3(b,a), levenshtein('',a), editdist3(b,'') FROM words"
    ).unwrap();
    assert_eq!(
        out.rows,
        [
            vec![BigInt(2), BigInt(2), BigInt(2), BigInt(0)],
            vec![BigInt(1), BigInt(1), BigInt(0), BigInt(1)],
            vec![Null, Null, Null, BigInt(1)],
            vec![Null, Null, BigInt(1), Null],
            vec![BigInt(1), BigInt(1), BigInt(3), BigInt(2)],
        ]
    );
}

#[test]
fn constant_distance_can_select_a_capture_group() {
    let out = Session::default()
        .execute_one("SELECT regexp_extract('ab', '(a)', CAST(editdist3('a','b') AS INTEGER))")
        .unwrap();
    assert_eq!(out.rows, [vec![pointer::Value::Text("a".into())]]);
}

#[test]
fn rejects_invalid_calls() {
    for sql in [
        "SELECT levenshtein('a')",
        "SELECT editdist3('a','b','c')",
        "SELECT regexp_extract('ab', '(a)', editdist3('a','b'))",
        "SELECT levenshtein(3,'a')",
        "SELECT editdist3('a',missing)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

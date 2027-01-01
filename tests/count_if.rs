use pointer::{Session, Value::*};

#[test]
fn counts_only_true_per_group() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "SELECT g, count_if(b), COUNTIF(DISTINCT b), countif(b IS NULL)
         FROM (VALUES (1,true),(1,false),(1,true),(1,NULL),(2,NULL),(3,false)) t(g,b)
         GROUP BY g ORDER BY g",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Int(1), HugeInt(2), HugeInt(1), HugeInt(1)],
            vec![Int(2), HugeInt(0), HugeInt(0), HugeInt(1)],
            vec![Int(3), HugeInt(0), HugeInt(0), HugeInt(0)],
        ]
    );
}

#[test]
fn scalar_and_empty_predicates() {
    let mut db = Session::default();
    for (sql, expected) in [
        (
            "SELECT countif(true), count_if(false), countif(NULL), count_if('true')",
            vec![HugeInt(1), HugeInt(0), HugeInt(0), HugeInt(1)],
        ),
        (
            "SELECT count_if(x=1), countif(true), countif('bad') FROM range(0) t(x)",
            vec![HugeInt(0), HugeInt(0), HugeInt(0)],
        ),
        (
            "SELECT countif(true) FROM range(1) WHERE false",
            vec![HugeInt(0)],
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [expected], "{sql}");
    }
}

#[test]
fn requires_one_boolean_argument_even_on_empty_input() {
    for arg in ["", "*", "true, false", "1", "CAST('true' AS VARCHAR)"] {
        let sql = format!("SELECT count_if({arg}) FROM range(0)");
        assert!(Session::default().execute_one(&sql).is_err(), "{sql}");
    }
}

#[test]
fn invalid_boolean_literal_fails_when_evaluated() {
    assert!(
        Session::default()
            .execute_one("SELECT countif('bad')")
            .is_err()
    );
}

#[test]
fn sum_bool_predicates() {
    let mut db = Session::default();
    db.execute(
        "CREATE TABLE integers(i INTEGER);
         INSERT INTO integers SELECT CASE WHEN i%3=0 THEN NULL ELSE i END i FROM range(10000) t(i);",
    )
    .unwrap();
    let result = db
        .execute_one("SELECT COUNTIF(i > 500), COUNT_IF(i=1), COUNTIF(i IS NULL) FROM integers")
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![HugeInt(6332), HugeInt(1), HugeInt(3334)]]
    );
}

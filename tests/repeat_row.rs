use pointer::{Session, Value::*};

#[test]
fn repeat_row_function_is_independent_of_same_named_cte() {
    let result = Session::default()
        .execute_one("WITH repeat_row AS (SELECT * FROM repeat_row(7, num_rows=2)) FROM repeat_row")
        .unwrap();
    assert_eq!(result.rows, [vec![Int(7)], vec![Int(7)]]);
}

#[test]
fn bounds_repeated_payloads_before_limit() {
    let sql = format!(
        "FROM repeat_row('{}', num_rows=1000000) LIMIT 1",
        "x".repeat(8192)
    );
    assert_eq!(
        Session::default().execute_one(&sql).err().unwrap(),
        "repeat_row size limit"
    );
}

#[test]
fn validates_constants_even_when_ctas_skips_creation() {
    let mut db = Session::default();
    db.execute_one("CREATE TABLE t(a INT)").unwrap();
    for args in ["1,num_rows=NULL", "1,num_rows=-1", "'x'::int,num_rows=1"] {
        let sql = format!("CREATE TABLE IF NOT EXISTS t AS SELECT * FROM repeat_row({args})");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
    db.execute_one("CREATE TABLE IF NOT EXISTS t AS SELECT * FROM repeat_row(1,num_rows=1000001)")
        .unwrap();
}

#[test]
fn repeats_typed_values_with_default_names_and_aliases() {
    let mut db = Session::default();
    let result = db
        .execute_one("SELECT * FROM repeat_row(NULL, 1 + 2, '52', true = false, num_rows=2)")
        .unwrap();
    assert_eq!(result.names, ["column0", "column1", "column2", "column3"]);
    assert_eq!(
        result.rows,
        vec![vec![Null, Int(3), Text("52".into()), Bool(false)]; 2]
    );
    let result = db
        .execute_one("SELECT t.x, column1 FROM repeat_row(7::bigint, 'a', NUM_ROWS := 1+1) t(x)")
        .unwrap();
    assert_eq!(result.rows, vec![vec![BigInt(7), Text("a".into())]; 2]);
    let result = db
        .execute_one("SELECT repeat_row.column0 FROM repeat_row(1, num_rows => 0)")
        .unwrap();
    assert_eq!(result.names, ["column0"]);
    assert!(result.rows.is_empty());
    let result = db
        .execute_one("FROM repeat_row(1, num_rows=10000)")
        .unwrap();
    assert_eq!(result.rows.len(), 10000);
    assert!(result.rows.iter().all(|r| r == &[Int(1)]));
}

#[test]
fn rejects_invalid_repeat_arguments_before_materialization() {
    let mut db = Session::default();
    for (args, message) in [
        ("", "No function matches"),
        ("1", "No function matches"),
        ("num_rows=3", "requires at least one column"),
        ("1,num_rows=NULL", "should be an integer"),
        ("1,num_rows=-1", "cannot be less than zero"),
        (
            "1,num_rows=-9223372036854775808",
            "cannot be less than zero",
        ),
        ("1,num_rows=1.5", "No function matches"),
        ("1,num_rows=true", "No function matches"),
        ("1,num_rows=1,num_rows=2", "Duplicate named argument"),
        ("num_rows=1,2", "Unnamed parameters"),
        ("1,num_rows=1000001", "repeat_row limit"),
    ] {
        let err = db
            .execute_one(&format!("FROM repeat_row({args}) LIMIT 1"))
            .err()
            .unwrap();
        assert!(err.contains(message), "{args}: {err}");
    }
}

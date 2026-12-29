use pointer::{Session, Value::*};

#[test]
fn three_valued_or() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select x or true, x or false, x or null
         from (values (true), (false), (null)) t(x)",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Bool(true), Bool(true), Bool(true)],
            vec![Bool(true), Bool(false), Null],
            vec![Bool(true), Null, Null],
        ]
    );
}

#[test]
fn disjunction_has_lowest_precedence() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select 1=1 OR 2=3 and false, (true or false) and false,
                false and null or true, false or null or false,
                null is not null or null is null",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Bool(true), Bool(false), Bool(true), Null, Bool(true)]]
    );
}

#[test]
fn filter_only_keeps_true_and_binds_both_sides() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select x from (values (1),(2),(3),(null)) t(x)
         where x=1 or x>1 and x<3 or x is null order by 1",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1)], vec![Int(2)], vec![Null]]);
    assert!(
        db.execute_one("select 1 where null or false")
            .unwrap()
            .rows
            .is_empty()
    );
    assert!(db.execute_one("select 1 where true or missing").is_err());
    assert!(db.execute_one("select false or 'invalid'").is_err());
}

#[test]
fn not_and_between_bind_before_or() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select not true or true, not (false or null),
                2 between 1 and 3 or false and false,
                false or 2 not between 1 and 3 and true,
                not 4 between 1 and 3 or null,
                false or 2 between null and 3",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Bool(true),
            Null,
            Bool(true),
            Bool(false),
            Bool(true),
            Null
        ]]
    );
}

#[test]
fn describe_preserves_or_in_boolean_defaults() {
    let mut db = Session::default();
    db.execute_one("create table t(b bool default false or 4 not between 1 and 3)")
        .unwrap();
    let rows = db.execute_one("describe t").unwrap().rows;
    assert_eq!(
        rows[0][4],
        Text("(FALSE OR (NOT (4 BETWEEN 1 AND 3)))".into())
    );
}

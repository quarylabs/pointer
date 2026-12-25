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

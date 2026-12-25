use pointer::{Session, Value::*};

#[test]
fn distinct_is_two_valued_without_changing_equality() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select x is distinct from y, x is not distinct from y, x = y
         from (values (null,null),(null,1),(1,null),(1,1),(1,2)) t(x,y)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Bool(false), Bool(true), Null],
            vec![Bool(true), Bool(false), Null],
            vec![Bool(true), Bool(false), Null],
            vec![Bool(false), Bool(true), Bool(true)],
            vec![Bool(true), Bool(false), Bool(false)],
        ]
    );
    let out = db
        .execute_one("select 3 is not distinct from 1 + 2.0 and 'x' is distinct from 'X'")
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true)]]);
    let out = db
        .execute_one("select false is not distinct from 2 > 3, 2 > 3 is distinct from 1 = 1")
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(true)]]);
}

#[test]
fn truth_tests_including_unknown() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select x is true, x is not true, x is false, x is not false,
                x is unknown, x is not unknown
         from (values (true),(false),(null)) t(x)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            [true, false, false, true, false, true].map(Bool),
            [false, true, true, false, false, true].map(Bool),
            [false, true, false, true, true, false].map(Bool),
        ]
    );
    let out = db
        .execute_one(
            "select -1 is true, 0 is false, 0.25 is true, 'YES' is true, 1 = null is not false",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true); 5]]);
    let out = db
        .execute_one("select 'ON' is true, 'Off' is false, 'off' is not true")
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true); 3]]);
    assert!(db.execute_one("select 'maybe' is not true").is_err());
}

#[test]
fn anti_join_matches_null_and_binds_both_sides() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select x from (values (1),(2),(null)) a(x)
         anti join (values (null),(2)) b(y) on x is not distinct from y
         where x is not false",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1)]]);
    for sql in [
        "select 1 is distinct from missing",
        "select 1 is distinct 2",
        "select 1 is not",
        "select x is distinct from y from (values (1,2)) t(x,y) group by x",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

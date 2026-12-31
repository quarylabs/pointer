use pointer::{Session, Value::*};

#[test]
fn compound_constant_tests_skip_unused_subqueries() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select case when (not true) is true then (select 1 union all select 2) else 3 end,
                exists(select x from (select (select 1 union all select 2) as x) t
                       where (not true) is distinct from false)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(3), Bool(false)]]);
}

#[test]
fn exists_preserves_narrow_overflow_in_truth_tests() {
    for sql in [
        "select exists(select 1 where (127::tinyint + 1) is false)",
        "select exists(select 1 where (127::tinyint + 1) is distinct from 128)",
        "select exists(select 1 where ((not false) is true) = (127::tinyint + 1 > 128))",
    ] {
        assert_eq!(
            Session::default().execute_one(sql).unwrap_err(),
            "integer overflow"
        );
    }
}

#[test]
fn constant_truth_tests_skip_unused_scalars() {
    let out = Session::default()
        .execute_one(
            "select case when 0::tinyint is true then (select 1 union all select 2) else 3 end,
                    case when 1::smallint is distinct from 1 then (select 1 union all select 2) else 4 end,
                    (select -1::tinyint) is true",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(3), Int(4), Bool(true)]]);
}

#[test]
fn qualify_binds_alias_and_window_inside_is_predicates() {
    let out = Session::default()
        .execute_one(
            "select i, i > 0 as positive from (values (0),(1),(2)) t(i)
             qualify positive is true and row_number() over (order by i) is not distinct from 2",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1), Bool(true)]]);
}

#[test]
fn comparisons_bind_before_is_then_and_then_or() {
    let out = Session::default()
        .execute_one(
            "select null is not true or false and 1 is distinct from 1,
                false or true and false is not distinct from 2 > 3,
                false or null is true",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(true), Bool(false)]]);
}

#[test]
fn describe_preserves_truth_and_distinct_defaults() {
    let mut db = Session::default();
    db.execute_one(
        "create table t(a bool default null is not false,
        b bool default 1 between 1 and 2 is distinct from false,
        c bool default null is not distinct from null)",
    )
    .unwrap();
    let rows = db.execute_one("describe t").unwrap().rows;
    assert_eq!(rows[0][4], Text("(NULL IS NOT FALSE)".into()));
    assert_eq!(
        rows[1][4],
        Text("((1 BETWEEN 1 AND 2) IS DISTINCT FROM false)".into())
    );
    assert_eq!(rows[2][4], Text("(NULL IS NOT DISTINCT FROM NULL)".into()));
    let out = db
        .execute_one("select not null is true, not 1 between 1 and 2 is false")
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true), Bool(true)]]);
}

#[test]
fn describe_keeps_widening_cast_in_replayable_default() {
    let mut db = Session::default();
    db.execute_one("create table t(i bool default ((2147483647::bigint + 1) is true))")
        .unwrap();
    let rows = db.execute_one("describe t").unwrap().rows;
    let Text(sql) = &rows[0][4] else {
        panic!("missing default")
    };
    db.execute_one(&format!("create table copy_t(i bool default {sql})"))
        .unwrap();
}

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

use pointer::{Session, Value::*};

#[test]
fn inclusive_bounds_and_three_valued_negation() {
    let rows = Session::default()
        .execute_one(
            "select x between lo and hi, x not between lo and hi, not x between lo and hi
             from (values (1,1,2), (2,1,2), (1,2,1), (null,1,2), (2,null,null),
                          (2,null,2), (3,null,2), (1,2,null), (2,2,null)) t(x,lo,hi)",
        )
        .unwrap()
        .rows;
    let yes = vec![Bool(true), Bool(false), Bool(false)];
    let no = vec![Bool(false), Bool(true), Bool(true)];
    let unknown = vec![Null; 3];
    assert_eq!(
        rows,
        [
            yes.clone(),
            yes,
            no.clone(),
            unknown.clone(),
            unknown.clone(),
            unknown.clone(),
            no.clone(),
            no,
            unknown
        ]
    );
}

#[test]
fn between_binds_above_comparisons_and_below_arithmetic() {
    let row = Session::default()
        .execute_one(
            "select 1 + 2 between 1 + 2 and 2 * 2,
                    true = 3 between 2 and 4,
                    2 not between null and 3 is null,
                    not 1 between 2 and 3 and false,
                    'b' not between asymmetric 'c' and 'a',
                    not (false between false and true)",
        )
        .unwrap();
    assert_eq!(
        row.rows,
        [vec![
            Bool(true),
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(true),
            Bool(false)
        ]]
    );
}

#[test]
fn between_in_join_and_filter() {
    let out = Session::default()
        .execute_one(
            "select x from (values (1),(2),(3),(null)) a(x)
             join (values (1,3)) b(lo,hi) on x between lo and hi
             where x not between null and 1 and x between 1 and 2",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(2)]]);
}

#[test]
fn rejects_missing_bounds_and_unbound_columns() {
    for sql in [
        "select 1 between 0",
        "select 1 not between 0 and",
        "select 1 between missing and 2",
        "select 1 not between 2 and missing",
        "select x between 1 and y from (values (1,2)) t(x,y) group by x",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

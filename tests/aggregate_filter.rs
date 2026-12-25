use pointer::{Session, Value::*};

#[test]
fn filters_are_independent_after_where() {
    let out = Session::default()
        .execute_one(
            "SELECT count(*) FILTER (WHERE t.ok) AS accepted,
                    count(x) FILTER (ok), sum(x) FILTER (x > 1),
                    min(x) FILTER (WHERE ok IS NULL), count()
             FROM (VALUES (1,true,true), (NULL,true,true), (2,false,true),
                          (3,NULL,true), (-1,true,false)) t(x,ok,keep_row)
             WHERE keep_row",
        )
        .unwrap();
    assert_eq!(out.names[0], "accepted");
    assert_eq!(out.rows, [vec![Int(2), Int(1), Int(5), Int(3), Int(4)]]);
}

#[test]
fn rejected_rows_still_create_groups() {
    let out = Session::default()
        .execute_one(
            "SELECT k, count() FILTER (x > 0), sum(x) FILTER (WHERE x > 0),
                    min(x) FILTER (x > 0)
             FROM (VALUES (1,-2), (2,3), (1,NULL), (2,1)) t(k,x)
             GROUP BY k ORDER BY k",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(0), Null, Null],
            vec![Int(2), Int(2), Int(4), Int(1)]
        ]
    );
}

#[test]
fn empty_input_and_null_predicates_keep_initial_states() {
    for source in ["range(0)", "range(3)"] {
        let sql = format!(
            "SELECT count(*) FILTER (NULL), sum(1) FILTER (WHERE NULL),
                    min(1) FILTER (false) FROM {source}"
        );
        assert_eq!(
            Session::default().execute_one(&sql).unwrap().rows,
            [vec![Int(0), Null, Null]]
        );
    }
}

#[test]
fn filters_bind_even_on_empty_input_and_guard_argument_evaluation() {
    let mut db = Session::default();
    assert!(
        db.execute_one("SELECT count(*) FILTER (missing) FROM range(0)")
            .is_err()
    );
    assert!(db.execute_one("SELECT count(*) FILTER (WHERE)").is_err());
    assert!(
        db.execute_one("SELECT count(*) FILTER (true) FILTER (false)")
            .is_err()
    );
    assert_eq!(
        db.execute_one("SELECT sum(2147483647 + x) FILTER (x = 0) FROM (VALUES (1)) t(x)")
            .unwrap()
            .rows,
        [vec![Null]]
    );
}

#[test]
fn filtered_ctas_preserves_declared_alias_and_binds_case_insensitively() {
    let mut db = Session::default();
    db.execute_one(
        "CREATE TABLE totals AS SELECT count(*) FILTER (WHERE x BETWEEN 1 AND 2) AS KeptRows
         FROM (VALUES (1), (2), (3)) t(x)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("DESCRIBE totals").unwrap().rows[0][0],
        Text("KeptRows".into())
    );
    assert_eq!(
        db.execute_one("SELECT keptrows FROM totals").unwrap().rows,
        [vec![Int(2)]]
    );
}

#[test]
fn filter_precedes_distinct_and_keeps_per_group_state_independent() {
    let out = Session::default()
        .execute_one(
            "SELECT k, count(DISTINCT x) FILTER (WHERE p),
                    sum(DISTINCT x) FILTER (p OR x = 3),
                    product(DISTINCT x) FILTER (p), max(DISTINCT x) FILTER (p)
             FROM (VALUES (1,2,false), (1,2,true), (1,2,true), (1,3,false),
                          (2,2,true), (2,4,true), (2,NULL,true), (3,5,NULL)) t(k,x,p)
             GROUP BY k ORDER BY k",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(1), Int(5), Real(2.0), Int(2)],
            vec![Int(2), Int(2), Int(6), Real(8.0), Int(4)],
            vec![Int(3), Int(0), Null, Null, Null]
        ]
    );
}

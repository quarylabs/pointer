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
    assert_eq!(
        out.rows,
        [vec![BigInt(2), BigInt(1), HugeInt(5), Int(3), BigInt(4)]]
    );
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
            vec![Int(1), BigInt(0), Null, Null],
            vec![Int(2), BigInt(2), HugeInt(4), Int(1)]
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
            [vec![BigInt(0), Null, Null]]
        );
    }
}

#[test]
fn empty_input_still_reserves_the_filter_random_stream() {
    let mut db = Session::default();
    db.execute_one("SELECT setseed(0.42)").unwrap();
    db.execute_one("SELECT count(*) FILTER (random() < 0.5) FROM range(0)")
        .unwrap();
    assert_eq!(
        db.execute_one("SELECT random()").unwrap().rows,
        [vec![Real(0.44176862017860546)]]
    );
}

#[test]
fn filters_bind_even_on_empty_input() {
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
}

#[test]
fn excluded_rows_still_evaluate_aggregate_arguments() {
    let mut db = Session::default();
    for distinct in ["", "DISTINCT "] {
        let sql = format!(
            "SELECT sum({distinct}CAST(x AS INTEGER)) FILTER (WHERE keep_row)
             FROM (VALUES ('bad',false), ('3',true)) t(x,keep_row)"
        );
        assert!(db.execute_one(&sql).is_err());
        assert_eq!(
            db.execute_one(&format!("{sql} WHERE keep_row"))
                .unwrap()
                .rows,
            [vec![HugeInt(3)]]
        );
    }
}

#[test]
fn direct_reductions_respect_independent_numeric_filters() {
    let out = Session::default()
        .execute_one(
            "SELECT count(*) FILTER (x), sum(x) FILTER (x > 1), max(x) FILTER (x < 2)
             FROM (VALUES (0), (1), (2)) t(x)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(2), HugeInt(2), Int(1)]]);
}

#[test]
fn filtered_reductions_can_start_in_any_group_order() {
    let out = Session::default()
        .execute_one(
            "SELECT k, avg(x) FILTER (p), arg_max(x,y) FILTER (p)
             FROM (VALUES (1,8,9,false), (2,NULL,4,true), (2,6,1,true),
                          (1,2,3,true), (1,4,2,true), (3,7,5,false)) t(k,x,y,p)
             GROUP BY k ORDER BY k",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Real(3.0), Int(2)],
            vec![Int(2), Real(6.0), Int(6)],
            vec![Int(3), Null, Null]
        ]
    );
}

#[test]
fn filtered_arg_min_evaluates_excluded_keys() {
    let sql = "SELECT arg_min(x, CAST(y AS INTEGER)) FILTER (x > 0)
               FROM (VALUES (0,'bad'), (1,'2')) t(x,y)";
    assert!(Session::default().execute_one(sql).is_err());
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
        [vec![BigInt(2)]]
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
            vec![Int(1), BigInt(1), HugeInt(5), Real(2.0), Int(2)],
            vec![Int(2), BigInt(2), HugeInt(6), Real(8.0), Int(4)],
            vec![Int(3), BigInt(0), Null, Null, Null]
        ]
    );
}

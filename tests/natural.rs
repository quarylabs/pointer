use pointer::{Session, Value::*};

#[test]
fn shared_names_match_in_left_order_and_preserve_duplicates() {
    let out = Session::default()
        .execute_one(
            r#"select * from (values (9,1,2),(8,null,2),(5,3,4)) a(v,x,y)
               natural inner join (values (2,1,5),(2,1,5),(3,1,6),(2,null,7),(4,3,8),(2,3,9))
               b(y,"X",w) order by v"#,
        )
        .unwrap();
    assert_eq!(out.names, ["v", "x", "y", "w"]);
    assert_eq!(
        out.rows,
        [
            vec![Int(5), Int(3), Int(4), Int(8)],
            vec![Int(9), Int(1), Int(2), Int(5)],
            vec![Int(9), Int(1), Int(2), Int(5)],
        ]
    );
}

#[test]
fn case_preserving_window_aliases_are_also_shared_keys() {
    let out = Session::default()
        .execute_one(
            "select k,rn,a.rn,b.rn from
             (select 1 as k,row_number() over (order by i) as RN from range(2) t(i)) a
             natural join (values (1,2)) b(k,rn)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1), BigInt(2), BigInt(2), Int(2)]]);
}

#[test]
fn order_by_resolves_the_merged_key_without_changing_its_spelling() {
    let out = Session::default()
        .execute_one(
            "select * from (select row_number() over (order by i) as RN from range(2) t(i)) a
             natural join range(3) b(rn) order by rn desc",
        )
        .unwrap();
    assert_eq!(out.names, ["RN"]);
    assert_eq!(out.rows, [vec![BigInt(2)], vec![BigInt(1)]]);
}

#[test]
fn full_join_keeps_both_null_rows_and_qualified_keys() {
    let out = Session::default()
        .execute_one(
            "select *, a.k, b.k from (values (1),(2),(null)) a(k)
             natural full outer join (values (2),(3),(null)) b(k) order by 1",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(1), Null],
            vec![Int(2), Int(2), Int(2)],
            vec![Int(3), Null, Int(3)],
            vec![Null, Null, Null],
            vec![Null, Null, Null],
        ]
    );
}

#[test]
fn chains_use_the_merged_slot_once() {
    let out = Session::default()
        .execute_one(
            "select *, a.k, b.k, c.k from (values (1)) a(k)
             full join (values (2)) b(k) using(k)
             natural right join (values (2,5),(3,6)) c(k,v)
             natural join (values (2),(3)) d(k) order by 1",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(2), Int(5), Null, Int(2), Int(2)],
            vec![Int(3), Int(6), Null, Null, Int(3)],
        ]
    );
}

#[test]
fn left_semi_and_anti_use_equality_not_null_safe_matching() {
    for (kind, expected) in [
        ("left", vec![vec![Int(1)], vec![Int(1)], vec![Null]]),
        ("semi", vec![vec![Int(1)]]),
        ("anti", vec![vec![Null]]),
    ] {
        let sql = format!(
            "select * from (values (1),(null)) a(k)
             natural {kind} join (values (1),(1),(null)) b(k) order by 1"
        );
        assert_eq!(Session::default().execute_one(&sql).unwrap().rows, expected);
    }
}

#[test]
fn rejects_missing_or_ambiguous_keys_and_extra_constraints() {
    let mut db = Session::default();
    let error = db
        .execute_one("select * from range(0) a(x) natural join range(0) b(y)")
        .unwrap_err();
    assert!(error.contains("No columns found to join"));
    for sql in [
        "select * from range(0) a(x) cross join range(0) b(x) natural join range(0) c(x)",
        "select * from range(1) a(x) natural cross join range(1) b(x)",
        "select * from range(1) a(x) natural join range(1) b(x) on true",
        "select * from range(1) a(x) natural join range(1) b(x) using(x)",
        "select * from range(1) natural",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

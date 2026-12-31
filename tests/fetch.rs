use pointer::{
    Session,
    Value::{BigInt, Bool},
};

#[test]
fn fetch_pages_sorted_rows_with_limit_counts() {
    let mut db = Session::default();
    for (clause, expected) in [
        ("fetch first row only", vec![4]),
        ("offset 1 row fetch next rows only", vec![3]),
        ("fetch first (1+1) rows only offset 1 rows", vec![3, 2]),
        ("offset 2 fetch next 0 rows only", vec![]),
        ("fetch first null rows only offset 3", vec![1, 0]),
        ("limit 2 offset 1+1 rows", vec![2, 1]),
        ("offset 3 rows", vec![1, 0]),
    ] {
        let sql = format!("from range(5) r(i) order by i desc {clause}");
        let rows = db.execute_one(&sql).unwrap().rows;
        assert_eq!(
            rows,
            expected
                .into_iter()
                .map(|i| [BigInt(i)])
                .collect::<Vec<_>>(),
            "{sql}"
        );
    }
    assert_eq!(
        db.execute_one("select 2 in ((select 1 union all select 2) fetch next row only)")
            .unwrap()
            .rows,
        [[Bool(false)]]
    );
}

#[test]
fn fetch_requires_a_complete_clause_and_shares_the_limit_slot() {
    for clause in [
        "fetch 1 row only",
        "fetch first 1 only",
        "fetch next rows",
        "fetch first 1 row with ties",
        "fetch next -1 rows only",
        "fetch first row only limit 2",
        "limit 2 fetch next row only",
        "fetch first row only fetch next row only",
        "offset 1 row fetch first row only offset 1",
        "limit 1 rows",
    ] {
        let sql = format!("select 1 {clause}");
        assert!(Session::default().execute_one(&sql).is_err(), "{sql}");
    }
}

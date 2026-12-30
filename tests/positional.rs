use pointer::{Session, Value::*};

#[test]
fn positional_pairs_in_order_and_pads_either_input() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select a.*, b.*, c.* from range(2) a(i)
         positional join range(3) b(j) positional join range(4) c(k)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![BigInt(0), BigInt(0), BigInt(0)],
            vec![BigInt(1), BigInt(1), BigInt(1)],
            vec![Null, BigInt(2), BigInt(2)],
            vec![Null, Null, BigInt(3)],
        ]
    );
    assert_eq!(
        db.execute_one(
            "select * from range(3) a(i) positional join
         (select coalesce(j, 99) + 2 as x from range(1) s(j)) b"
        )
        .unwrap()
        .rows,
        [
            vec![BigInt(0), BigInt(2)],
            vec![BigInt(1), Null],
            vec![BigInt(2), Null]
        ]
    );
    assert_eq!(
        db.execute_one("from range(0) a(i) positional join range(1) b(j)")
            .unwrap()
            .rows,
        [vec![Null, BigInt(0)]]
    );
    assert!(
        db.execute_one("from range(1) positional join range(1) on true")
            .is_err()
    );
}

#[test]
fn positional_limit_counts_survivors_and_reads_whole_input_vectors() {
    let mut db = Session::default();
    db.execute_one("create table peek_rows as select range as i from range(6000)")
        .unwrap();
    let projected = "(select case when i >= 4096 then cast('bad' as bigint) else i end as x
                      from peek_rows where i <> 2047) a";
    for from in [
        format!("{projected} positional join range(4095) b(j)"),
        format!("range(4095) b(j) positional join {projected}"),
    ] {
        let sql = format!("select count(*), sum(x) from (select a.x from {from} limit 4095)");
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            [vec![BigInt(4095), HugeInt(8384513)]]
        );
        assert!(
            db.execute_one(&format!("select x from {from} limit 1 offset 4095"))
                .is_err()
        );
        // A longer peer requires the filtered input to refill for the last slot.
        assert!(
            db.execute_one(&sql.replace("range(4095)", "range(4096)"))
                .is_err()
        );
        let early_error = from.replace("4096", "2048");
        assert!(
            db.execute_one(&format!("select x from {early_error} limit 1"))
                .is_err()
        );
        assert!(
            db.execute_one(&format!("select x from {early_error} limit 0"))
                .unwrap()
                .rows
                .is_empty()
        );
    }
}

#[test]
fn positional_demand_does_not_cross_blocking_operations_or_post_filters() {
    let mut db = Session::default();
    let from = "from range(4) a(i) positional join range(2) b(j)";
    for (query, expected) in [
        (
            format!("select i {from} where j is null limit 1"),
            BigInt(2),
        ),
        (
            format!("select i {from} order by i desc limit 1"),
            BigInt(3),
        ),
        (format!("select count(*) {from} limit 1"), BigInt(4)),
        (format!("select i {from} limit 1 offset 2"), BigInt(2)),
    ] {
        assert_eq!(db.execute_one(&query).unwrap().rows, [vec![expected]]);
    }
}

#[test]
fn streaming_wrapper_passes_demand_to_its_child() {
    let mut db = Session::default();
    let sql = "select x from (select * from
        (select case when i>=4096 then cast('bad' as bigint) else i end x from range(6000) r(i)) s
        ) a positional join range(1) b limit 1";
    assert_eq!(db.execute_one(sql).unwrap().rows, [vec![BigInt(0)]]);
}

#[test]
fn nested_positional_projection_evaluates_the_rest_of_the_vector() {
    let mut db = Session::default();
    let sql = "select x from (select case when i>=1 then cast('bad' as bigint) else i end x
        from range(3) a(i) positional join range(2) b(j)) c positional join range(1) d limit 1";
    assert!(
        db.execute_one(sql)
            .unwrap_err()
            .contains("invalid numeric cast")
    );
}

#[test]
fn stored_integer_filter_preserves_source_vector_boundaries() {
    let mut db = Session::default();
    db.execute_one("create table t as select range i, cast(range%2048 as int) k from range(6000)")
        .unwrap();
    let sql = "select x from (select case when i>=2048 then cast('bad' as bigint) else i end x
        from t where k=0) a positional join range(1) b limit 1";
    assert_eq!(db.execute_one(sql).unwrap().rows, [vec![BigInt(0)]]);
}

#[test]
fn limited_positional_scans_resolve_deferred_subqueries() {
    let sql = "select coalesce(1,(select 2+3),i) from range(2) a(i)
               positional join range(3) b(j) limit 1";
    assert_eq!(
        Session::default().execute_one(sql).unwrap().rows,
        [vec![BigInt(1)]]
    );
}

#[test]
fn unordered_exists_limits_positional_input_demand() {
    let sql = "select exists(select x from
       (select case when i>=4096 then cast('bad' as bigint) else i end x from range(6000) r(i)) a
       positional join range(2) b limit 1)";
    assert_eq!(
        Session::default().execute_one(sql).unwrap().rows,
        [vec![Bool(true)]]
    );
}

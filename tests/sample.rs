use pointer::{Row, Session, Value::*};

fn rows(sql: &str) -> Vec<Row> {
    Session::default().execute(sql).unwrap().pop().unwrap().rows
}

// Single-threaded DuckDB 0a7e8df597, including output order.
#[test]
fn seeded_rows_and_percentage_resampling() {
    let fixed = [3, 5, 7, 9, 4].map(|i| vec![BigInt(i)]);
    for clause in [
        "5 rows (reservoir,42)",
        "reservoir(5) repeatable(42)",
        "(5 rows) repeatable(42)",
    ] {
        assert_eq!(
            rows(&format!("select * from range(10) using sample {clause}")),
            fixed
        );
    }
    assert_eq!(
        rows("from range(10) using sample 50% (reservoir,42)"),
        [4, 3, 8, 7, 5].map(|i| vec![BigInt(i)])
    );
    assert_eq!(
        rows("select * from range(100) using sample 10 (reservoir,250)"),
        [27, 30, 46, 43, 81, 77, 35, 6, 96, 71].map(|i| vec![BigInt(i)])
    );
}

#[test]
fn computed_insert_preserves_sampled_rows() {
    assert_eq!(
        rows(
            "create table src as select i from range(10) t(i);
              create table dst(i bigint, v varchar);
              insert into dst select i, concat('x', i) from src using sample 5 (reservoir,42);
              select * from dst order by i"
        ),
        [3, 4, 5, 7, 9].map(|i| vec![BigInt(i), Text(format!("x{i}"))])
    );
}

#[test]
fn connection_stream_and_explicit_seed_are_independent() {
    let mut db = Session::default();
    for _ in 0..2 {
        db.execute_one("select setseed(0.42)").unwrap();
        db.execute_one("from range(10) using sample 5 (reservoir,0)")
            .unwrap();
        assert_eq!(
            db.execute_one("from range(10) using sample 5")
                .unwrap()
                .rows,
            [2, 8, 3, 6, 4].map(|i| vec![BigInt(i)])
        );
    }
}

#[test]
fn after_join_before_filter_group_and_top_n() {
    assert_eq!(
        rows("select count(*) from range(3) a cross join range(4) b using sample 5"),
        [vec![BigInt(5)]]
    );
    assert_eq!(
        rows(
            "select count(*),sum(i) from range(10) t(i) where i > 4 using sample 5 (reservoir,42)"
        ),
        [vec![BigInt(3), HugeInt(21)]]
    );
    let setup = "create table t as select i::int as k, i*10 as v from range(10) r(i);";
    assert!(
        rows(&format!(
            "{setup} select * from t where k=0 using sample 5 (reservoir,42)"
        ))
        .is_empty()
    );
    assert_eq!(
        rows(&format!(
            "{setup} select * from t using sample 5 (reservoir,42) order by k limit 2"
        )),
        [vec![Int(3), BigInt(30)], vec![Int(4), BigInt(40)]]
    );
    assert_eq!(
        rows(&format!(
            "{setup} select k,count(*) from t group by k using sample 5 (reservoir,42) order by k limit 2"
        )),
        [vec![Int(3), BigInt(1)], vec![Int(4), BigInt(1)]]
    );
}

#[test]
fn cardinality_and_uniqueness_across_chunks() {
    assert_eq!(
        rows("select 7, count(*), count(*) from range(10) using sample 5 (reservoir,42)"),
        [vec![Int(7), BigInt(5), BigInt(5)]]
    );
    for (n, clause, k) in [
        (0, "2", 0),
        (10, "0", 0),
        (10, "20", 10),
        (3, "50% (reservoir)", 2),
        (100010, "50 percent (reservoir,42)", 50010),
        (200000, "1% (reservoir,42)", 2000),
        (200000, "5000 rows (reservoir,42)", 5000),
        (1000000, "10 rows (reservoir,1)", 10),
    ] {
        let from = format!("from range({n}) t(i) using sample {clause}");
        assert_eq!(
            rows(&format!("select count(*),count(distinct i) {from}")),
            [vec![BigInt(k), BigInt(k)]]
        );
        assert_eq!(rows(&format!("select count(*) {from}")), [vec![BigInt(k)]]);
    }
    assert_eq!(
        rows("select count(*) from range(2000000) using sample 1000100"),
        [vec![BigInt(1000100)]]
    );
}

#[test]
fn unsupported_methods_and_invalid_bounds_fail() {
    for clause in [
        "-1",
        "'2'",
        "101% (reservoir)",
        "10%",
        "1 (system)",
        "1 (reservoir,-1)",
        "1 (reservoir,9223372036854775808)",
    ] {
        assert!(
            Session::default()
                .execute_one(&format!("from range(10) using sample {clause}"))
                .is_err(),
            "{clause}"
        );
    }
    assert!(
        Session::default()
            .execute_one("select count(*) from range(0,1,0) using sample 0")
            .is_err()
    );
}

#[test]
fn weighted_reservoir_switch_and_skips() {
    for (n, expected) in [
        (122879, [17340, 3007, 3616, 13712, 53558]),
        (122880, [3133, 29119, 45895, 31094, 1528]),
        (122881, [3133, 29119, 45895, 31094, 1528]),
        (124928, [10577, 25253, 120746, 51280, 53323]),
        (200000, [73553, 48789, 74373, 6463, 164495]),
    ] {
        let sql = format!("from range({n}) using sample 5000 (reservoir,42) limit 5");
        assert_eq!(rows(&sql), expected.map(|i| vec![BigInt(i)]));
    }
    assert_eq!(
        rows("from range(1000000) using sample 10 (reservoir,1)"),
        [
            991046, 553195, 159494, 803675, 464129, 685564, 508946, 10987, 153940, 178124
        ]
        .map(|i| vec![BigInt(i)])
    );
    assert_eq!(
        rows("select max(i) from range(122881) t(i) using sample 122879 (reservoir,1)"),
        [vec![BigInt(122880)]]
    );
}

#[test]
fn sample_seed_precedes_projection_streams() {
    let result = rows(
        "set threads=1; select setseed(0.42); select range, random() from range(10) using sample 5",
    );
    assert_eq!(result[0], [BigInt(2), Real(0.2752233459161992)]);
    assert_eq!(
        result.iter().map(|r| r[0].clone()).collect::<Vec<_>>(),
        [2, 8, 3, 6, 4].map(BigInt)
    );
}

#[test]
fn seeds_retain_all_63_bits_on_every_target() {
    assert_eq!(
        rows("from range(10) using sample 5 (reservoir,4294967296)"),
        [9, 1, 7, 2, 4].map(|i| vec![BigInt(i)])
    );
    assert_eq!(
        rows("from range(10) using sample reservoir(5) repeatable(4294967297)"),
        [8, 5, 2, 4, 6].map(|i| vec![BigInt(i)])
    );
}

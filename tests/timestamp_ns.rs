use pointer::{Session, Value};

fn rows(db: &mut Session, sql: &str) -> Vec<String> {
    db.execute_one(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[test]
fn text_rounds_at_nine_digits_and_casts_round_once_from_signed_ticks() {
    let db = &mut Session::default();
    assert_eq!(
        rows(
            db,
            "select timestamp(7) '1970-01-01 00:00:00.0000000015',
        timestamp(8) '1970-01-01 00:00:00.0000000025',
        timestamp(9) '1970-01-01 23:59:59.9999999995',
        typeof(null::timestamp(6)),typeof(null::timestamp_ns)"
        ),
        [
            "1970-01-01 00:00:00.000000002|1970-01-01 00:00:00.000000002|1970-01-02 00:00:00|TIMESTAMP|TIMESTAMP_NS"
        ]
    );
    assert_eq!(
        rows(
            db,
            "select t::timestamp,t::timestamp_ms,t::timestamp_s from (values
        (timestamp_ns '1969-12-31 23:59:59.5'),
        (timestamp_ns '1969-12-31 23:59:59.9999995'),
        (timestamp_ns '1970-01-01 00:00:00.0000005'),
        (timestamp_ns '1970-01-01 00:00:00.000499999'),
        (timestamp_ns '1970-01-01 00:00:00.499999999'),
        (timestamp_ns '1970-01-01 00:00:00.5')) v(t) order by t"
        ),
        [
            "1969-12-31 23:59:59.5|1969-12-31 23:59:59.5|1969-12-31 23:59:59",
            "1969-12-31 23:59:59.999999|1970-01-01 00:00:00|1970-01-01 00:00:00",
            "1970-01-01 00:00:00.000001|1970-01-01 00:00:00|1970-01-01 00:00:00",
            "1970-01-01 00:00:00.0005|1970-01-01 00:00:00|1970-01-01 00:00:00",
            "1970-01-01 00:00:00.5|1970-01-01 00:00:00.5|1970-01-01 00:00:00",
            "1970-01-01 00:00:00.5|1970-01-01 00:00:00.5|1970-01-01 00:00:01",
        ]
    );
}

#[test]
fn finite_bounds_exclude_both_infinity_encodings() {
    let db = &mut Session::default();
    assert_eq!(
        rows(
            db,
            "select timestamp_ns '1677-09-21 00:12:43.145224192',
        timestamp_ns '1677-09-21 00:12:43.145224194',
        timestamp_ns '2262-04-11 23:47:16.854775806',
        timestamp '1677-09-21 00:12:43.145225'::timestamp_ns,
        timestamp '2262-04-11 23:47:16.854775'::timestamp_ns"
        ),
        [concat!(
            "1677-09-21 00:12:43.145224192|1677-09-21 00:12:43.145224194|",
            "2262-04-11 23:47:16.854775806|1677-09-21 00:12:43.145225|2262-04-11 23:47:16.854775"
        )]
    );
    assert_eq!(
        db.execute_one_detailed("select timestamp '2262-04-11 23:47:16.854776'::timestamp_ns")
            .unwrap_err()
            .to_string(),
        "Conversion Error: Could not convert Timestamp to higher precision."
    );
    for expr in [
        "'1677-09-21 00:12:43.145224191'",
        "'1677-09-21 00:12:43.145224193'",
        "'2262-04-11 23:47:16.854775807'",
        "'2262-04-11 23:47:16.854775808'",
        "timestamp '1677-09-21 00:12:43.145224'",
        "timestamp '2262-04-11 23:47:16.854776'",
        "timestamp_ms '1677-09-21 00:12:43.145'",
        "timestamp_s '2262-04-11 23:47:17'",
        "date '1677-09-21'",
    ] {
        assert!(
            db.execute_one(&format!("select {expr}::timestamp_ns"))
                .is_err()
        );
        assert_eq!(
            rows(db, &format!("select try_cast({expr} as timestamp_ns)")),
            ["NULL"]
        );
    }
}

#[test]
fn mixed_precision_preserves_single_nanoseconds() {
    let db = &mut Session::default();
    assert_eq!(
        rows(
            db,
            "select typeof([n,t]),typeof(coalesce(m,n)),n>m,n>t,n=t,n>date 'epoch',
        n='1970-01-01 00:00:00.000000001',date '1992-01-01'::timestamp_ns
        from (select timestamp_ns '1970-01-01 00:00:00.000000001' n,
        timestamp 'epoch' t,timestamp_ms 'epoch' m) v"
        ),
        ["TIMESTAMP_NS[]|TIMESTAMP_NS|true|true|false|true|true|1992-01-01 00:00:00"]
    );
    assert_eq!(
        rows(
            db,
            "select t::date,second(t),microsecond(t) from
        (select timestamp_ns '1969-12-31 23:59:59.999999999' t) v"
        ),
        ["1970-01-01|59|59999999"]
    );
}

#[test]
fn nanoseconds_survive_lists_and_snapshot_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(v timestamp_ns);
        insert into t values ('1677-09-22'),('2262-04-11 23:47:16.854775806'),
        ('1970-01-01 00:00:00.000000002'),('1970-01-01 00:00:00.000000001'),
        (date '-infinity'),(timestamp 'infinity'),(null);
        create table a as select list_extract([v],1) col,[v] xs from t",
    )
    .unwrap();
    let db = &mut db.restart().unwrap();
    assert!(matches!(
        db.execute_one("select col from a limit 1").unwrap().rows[0][0],
        Value::TimestampNs(_)
    ));
    assert_eq!(
        rows(db, "select typeof(col),xs,isinf(col) from a order by col"),
        [
            "TIMESTAMP_NS|[-infinity]|true",
            "TIMESTAMP_NS|['1677-09-22 00:00:00']|false",
            "TIMESTAMP_NS|['1970-01-01 00:00:00.000000001']|false",
            "TIMESTAMP_NS|['1970-01-01 00:00:00.000000002']|false",
            "TIMESTAMP_NS|['2262-04-11 23:47:16.854775806']|false",
            "TIMESTAMP_NS|[infinity]|true",
            "TIMESTAMP_NS|[NULL]|NULL",
        ]
    );
    assert_eq!(
        rows(db, "select count(*) from a join t on (a.col=t.v)"),
        ["6"]
    );
}

#[test]
fn precision_ten_uses_nanoseconds_but_eleven_is_invalid() {
    // Use fresh tables: a duplicate table error can mask an accepted modifier.
    for precision in [9, 10] {
        let db = &mut Session::default();
        db.execute_one(&format!("create table t(x timestamp({precision}))"))
            .unwrap();
        db.execute_one("insert into t values ('1970-01-01 00:00:00.1234567895')")
            .unwrap();
        assert_eq!(
            rows(db, "select typeof(x),x from t"),
            ["TIMESTAMP_NS|1970-01-01 00:00:00.12345679"]
        );
    }
    let db = &mut Session::default();
    assert!(db.execute_one("create table t(x timestamp(11))").is_err());
    assert_eq!(
        rows(
            db,
            "select timestamp(10) '1970-01-01 00:00:00.000000001',
        try_cast(timestamp '2262-04-11 23:47:16.854776' as timestamp(10))"
        ),
        ["1970-01-01 00:00:00.000000001|NULL"]
    );
}

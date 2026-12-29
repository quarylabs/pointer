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
fn ties_round_away_from_epoch_at_each_precision() {
    let db = &mut Session::default();
    assert_eq!(
        rows(
            db,
            "select t::timestamp_ms,t::timestamp_ms::timestamp_s from (values
        (timestamp '1969-12-31 23:59:59.500'),
        (timestamp '1969-12-31 23:59:59.998500'),
        (timestamp '1969-12-31 23:59:59.999500'),
        (timestamp '1969-12-31 23:59:59.999501'),
        (timestamp '1970-01-01 00:00:00.000499'),
        (timestamp '1970-01-01 00:00:00.000500'),
        (timestamp '1970-01-01 23:59:59.999500')) v(t) order by t"
        ),
        [
            "1969-12-31 23:59:59.5|1969-12-31 23:59:59",
            "1969-12-31 23:59:59.998|1970-01-01 00:00:00",
            "1969-12-31 23:59:59.999|1970-01-01 00:00:00",
            "1970-01-01 00:00:00|1970-01-01 00:00:00",
            "1970-01-01 00:00:00|1970-01-01 00:00:00",
            "1970-01-01 00:00:00.001|1970-01-01 00:00:00",
            "1970-01-02 00:00:00|1970-01-02 00:00:00",
        ]
    );
    assert_eq!(
        rows(
            db,
            "select timestamp(1) '1970-01-01 00:00:00.000499999',
        timestamp(2) '1969-12-31 23:59:59.999500001',typeof(null::timestamp(3)),
        try_cast(1 as timestamp_ms),
        try_cast(timestamp_ms 'epoch' as int)"
        ),
        ["1970-01-01 00:00:00.001|1969-12-31 23:59:59.999|TIMESTAMP_MS|NULL|NULL"]
    );
}

#[test]
fn mixed_precisions_promote_without_rounding_comparisons() {
    let db = &mut Session::default();
    let sql = "select typeof([s,m]),typeof([m,s]),typeof([date 'epoch',m]),typeof([m,t]),
        s<m,m<t,m='1970-01-01 00:00:00.0006','1970-01-01 00:00:00.0006'=m,
        typeof(coalesce(s,m)),typeof(case when true then m else t end),
        s::timestamp_ms,m::timestamp
        from (select timestamp_s 'epoch' s, timestamp_ms '1970-01-01 00:00:00.001' m,
                     timestamp '1970-01-01 00:00:00.0011' t) v";
    assert_eq!(
        rows(db, sql),
        [concat!(
            "TIMESTAMP_MS[]|TIMESTAMP_MS[]|TIMESTAMP_MS[]|TIMESTAMP[]|",
            "true|true|true|true|TIMESTAMP_MS|TIMESTAMP|",
            "1970-01-01 00:00:00|1970-01-01 00:00:00.001"
        )]
    );
    let union = "select typeof(x),x from (select timestamp_s 'epoch' x
        union all select timestamp_ms '1970-01-01 00:00:00.123') u order by x";
    assert_eq!(
        rows(db, union),
        [
            "TIMESTAMP_MS|1970-01-01 00:00:00",
            "TIMESTAMP_MS|1970-01-01 00:00:00.123",
        ]
    );
}

#[test]
fn rounding_must_stay_in_the_finite_microsecond_range() {
    let db = &mut Session::default();
    assert_eq!(
        rows(
            db,
            "select try_cast(t as timestamp_ms),
        try_cast(try_cast(t as timestamp_ms) as timestamp_s)
        from (values (timestamp '294247-01-10 04:00:54.775499'),
        (timestamp '294247-01-10 04:00:54.775500'),
        (timestamp '290309-12-21 (BC) 19:59:05.2245'),
        (timestamp '290309-12-21 (BC) 19:59:05.224501')) v(t)"
        ),
        [
            "294247-01-10 04:00:54.775|NULL",
            "NULL|NULL",
            "NULL|NULL",
            "290309-12-21 (BC) 19:59:05.225|NULL",
        ]
    );

    for sql in [
        "select timestamp '294247-01-10 04:00:54.775806'::timestamp_ms",
        "select timestamp '290309-12-21 (BC) 19:59:05.2245'::timestamp_ms",
        "select timestamp_ms '294247-01-10 04:00:54.775'::timestamp_s",
    ] {
        assert!(db.execute_one(sql).is_err());
    }
}

#[test]
fn milliseconds_survive_list_extraction_and_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t as select timestamp_ms '1970-01-01 00:00:00.0005' as v;
    insert into t values ('294247-01-10 04:00:54.775'),('290309-12-22 (BC) 00:00:00'),
        ('infinity'),(date '-infinity'),(null);
    create table a as select list_extract([v],1) col,[v] xs from t",
    )
    .unwrap();
    let db = &mut db.restart().unwrap();
    assert!(matches!(
        db.execute_one("select col from a limit 1").unwrap().rows[0][0],
        Value::TimestampMs(_)
    ));
    assert_eq!(
        rows(
            db,
            "select typeof(col),xs,col::date,isinf(col) from a order by col"
        ),
        [
            "TIMESTAMP_MS|[-infinity]|-infinity|true",
            "TIMESTAMP_MS|['290309-12-22 (BC) 00:00:00']|290309-12-22 (BC)|false",
            "TIMESTAMP_MS|['1970-01-01 00:00:00.001']|1970-01-01|false",
            "TIMESTAMP_MS|['294247-01-10 04:00:54.775']|294247-01-10|false",
            "TIMESTAMP_MS|[infinity]|infinity|true",
            "TIMESTAMP_MS|[NULL]|NULL|NULL",
        ]
    );
    assert_eq!(
        rows(db, "select count(*) from a join t on (a.col=t.v)"),
        ["5"]
    );
}

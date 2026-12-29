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
fn round_signed_seconds_and_widen_for_comparisons() {
    let db = &mut Session::default();
    assert_eq!(
        rows(
            db,
            "select t::timestamp_s, epoch(t::timestamp(0)) from (values
        (timestamp '1969-12-31 23:59:58.5'),
        (timestamp '1969-12-31 23:59:59.5'),
        (timestamp '1969-12-31 23:59:59.500001'),
        (timestamp '1970-01-01 00:00:00.499999'),
        (timestamp '1970-01-01 00:00:00.5'),
        (timestamp '1970-01-01 23:59:59.5')) v(t) order by t"
        ),
        [
            "1969-12-31 23:59:58|-2.0",
            "1969-12-31 23:59:59|-1.0",
            "1970-01-01 00:00:00|0.0",
            "1970-01-01 00:00:00|0.0",
            "1970-01-01 00:00:01|1.0",
            "1970-01-02 00:00:00|86400.0"
        ]
    );
    assert_eq!(
        rows(
            db,
            "select typeof(s),typeof([s,date 'epoch']),typeof([s,t]),s<t,
        s='1970-01-01 00:00:00.3',date 'epoch'=s, s::timestamp::varchar
        from (select timestamp(0) 'epoch' as s, timestamp '1970-01-01 00:00:00.3' as t) v"
        ),
        ["TIMESTAMP_S|TIMESTAMP_S[]|TIMESTAMP[]|true|true|true|1970-01-01 00:00:00"]
    );
    assert_eq!(
        rows(
            db,
            "select timestamp_s '1970-01-01 00:00:00.499999999',
        try_cast(1 as timestamp_s),try_cast(timestamp_s 'epoch' as int)"
        ),
        ["1970-01-01 00:00:01|NULL|NULL"]
    );
}

#[test]
fn finite_rounding_cannot_overflow_or_alias_infinity() {
    let db = &mut Session::default();
    // types/timestamp/timestamp_round_out_of_range.test
    assert_eq!(
        rows(
            db,
            "SELECT TIMESTAMP '294247-01-10 04:00:54.4'::TIMESTAMP_S,
        TIMESTAMP '2024-01-01 10:00:00.6'::TIMESTAMP_S"
        ),
        ["294247-01-10 04:00:54|2024-01-01 10:00:01"]
    );
    assert_eq!(
        rows(db, "select timestamp_s '290309-12-21 (BC) 19:59:05.500001'"),
        ["290309-12-21 (BC) 19:59:06"]
    );
    for s in [
        "290309-12-21 (BC) 19:59:05.224192",
        "290309-12-21 (BC) 19:59:05.5",
        "294247-01-10 04:00:54.5",
        "294247-01-10 04:00:54.775806",
    ] {
        assert!(
            db.execute_one(&format!("select timestamp '{s}'::timestamp_s"))
                .is_err()
        );
        assert_eq!(
            rows(
                db,
                &format!("select try_cast(timestamp '{s}' as timestamp_s)")
            ),
            ["NULL"]
        );
    }
}

#[test]
fn seconds_survive_ctas_list_extraction_and_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t as select '1970-01-01 00:00:00.5'::timestamp_s as v;
        insert into t values ('294247-01-10 04:00:54'), ('290309-12-22 (BC) 00:00:00'),
            ('infinity'),(date '-infinity'),(null);
        create table a as select list_extract([v],1) col, [v] as xs from t",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    assert!(matches!(
        db.execute_one("select col from a limit 1").unwrap().rows[0][0],
        Value::TimestampS(_)
    ));
    assert_eq!(
        rows(&mut db, "select count(*) from a join t on (a.col=t.v)"),
        ["5"]
    );
    assert_eq!(
        rows(
            &mut db,
            "select typeof(col),xs,col::date,isinf(col) from a order by col"
        ),
        [
            "TIMESTAMP_S|[-infinity]|-infinity|true",
            "TIMESTAMP_S|['290309-12-22 (BC) 00:00:00']|290309-12-22 (BC)|false",
            "TIMESTAMP_S|['1970-01-01 00:00:01']|1970-01-01|false",
            "TIMESTAMP_S|['294247-01-10 04:00:54']|294247-01-10|false",
            "TIMESTAMP_S|[infinity]|infinity|true",
            "TIMESTAMP_S|[NULL]|NULL|NULL"
        ]
    );
}

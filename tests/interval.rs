use pointer::Session;

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn timestamp_lists_step_from_the_previous_calendar_date() {
    assert_eq!(
        row(
            "select range(date '2024-01-31', timestamp '2024-04-29', interval '1 month'),
                    generate_series(date '2024-03-31', date '2024-01-29', -interval '1 month')"
        ),
        [
            "['2024-01-31 00:00:00', '2024-02-29 00:00:00', '2024-03-29 00:00:00']",
            "['2024-03-31 00:00:00', '2024-02-29 00:00:00', '2024-01-29 00:00:00']"
        ]
    );
    assert_eq!(
        row("select typeof(range(a,b,s)), array_length(range(a,b,s)), range(a,b,s)[4]
             from (values (timestamp '2000-01-01', timestamp '2005-01-01', interval '1 year')) t(a,b,s)"),
        ["TIMESTAMP[]", "5", "2003-01-01 00:00:00"]
    );
    assert_eq!(
        row(
            "select generate_series(timestamp '2024-01-01', '2024-01-01 00:00:00.000003',
                                    interval '2 microseconds')"
        ),
        ["['2024-01-01 00:00:00', '2024-01-01 00:00:00.000002']"]
    );
}

#[test]
fn timestamp_list_empty_null_and_invalid_steps() {
    assert_eq!(
        row(
            "select range(d,d,s), generate_series(d,d,s), range(d,d,interval '0 days'),
                    generate_series(d,date '2020-01-01',s), range(null,d,s), range(d,d,null)
             from (values (date '2024-01-01',interval '1 day')) t(d,s)"
        ),
        ["[]", "['2024-01-01 00:00:00']", "[]", "[]", "NULL", "NULL"]
    );
    for args in [
        "date '2020-01-01', date '2020-01-02', interval '1 month -30 days'",
        "timestamp '-infinity', timestamp '2020-01-01', interval '1 day'",
        "date '2020-01-01', date '2020-01-02', interval '1000000 years'",
        "date '2020-01-01', date '2020-01-02', 1",
        "'2020-01-01', '2020-01-02', interval '1 day'",
        "date '2020-01-01', date '2020-01-02'",
    ] {
        assert!(
            Session::default()
                .execute_one(&format!("select range({args})"))
                .is_err(),
            "{args}"
        );
    }
    let err = Session::default().execute_one(
        "select generate_series(timestamp '2020-01-01', timestamp '2020-01-01 00:00:01', interval '1 microsecond')"
    ).unwrap_err();
    assert!(err.contains("list length limit"), "{err}");
}

#[test]
fn components_and_text_round_trip() {
    assert_eq!(
        row(
            "select typeof(interval '0'), interval '1 year -2 months -1 day 35:04:03.1002',
        '1.5 months'::interval, '2 weeks 3 milliseconds ago'::interval, '42.5'::interval,
        interval '1 hour -00:30:00', interval '0.0000000005 day'"
        ),
        [
            "INTERVAL",
            "10 months -1 day 35:04:03.1002",
            "1 month 15 days",
            "-14 days -00:00:00.003",
            "00:00:42.5",
            "00:30:00",
            "00:00:00.000043"
        ]
    );
    assert_eq!(
        row(
            "select to_microseconds(-9223372036854775807 - 1)::varchar::interval,
        interval '9223372036854775807 microseconds'::varchar::interval"
        ),
        ["-2562047788:00:54.775808", "2562047788:00:54.775807"]
    );
}

#[test]
fn calendar_order_clamping_and_clock_carry() {
    assert_eq!(
        row("select date '2024-01-31' + interval '1 month 1 day',
    date_add(date '2000-02-29', interval 1 year),
    interval '30 days' + date '2024-01-31',
    timestamp '1970-01-01' - interval 1 microsecond,
    timestamp '2001-03-31 03:00' - interval '1 month 5 hours',
    date 'infinity' + interval '5 years'"),
        [
            "2024-03-01 00:00:00",
            "2001-02-28 00:00:00",
            "2024-03-01 00:00:00",
            "1969-12-31 23:59:59.999999",
            "2001-02-27 22:00:00",
            "infinity"
        ]
    );
}

#[test]
fn timestamp_differences_and_nulls() {
    assert_eq!(row("select typeof(date 'epoch' + null::interval), typeof(timestamp 'epoch' - date 'epoch'),
        timestamp '1969-12-30 23:59:59.999999' - date 'epoch',
        date 'epoch' - timestamp '1969-12-30 23:59:59.999999',
        timestamp 'epoch' + null::interval, null::interval / 0, to_days(null)"),
        ["TIMESTAMP","INTERVAL","-1 day -00:00:00.000001","1 day 00:00:00.000001","NULL","NULL","NULL"]);
}

#[test]
fn scaling_and_extraction() {
    assert_eq!(
        row(
            "select interval '2 days 3 months' * 1.1, 2 * interval '12 hours',
    interval '1 month 1 day' / 2, -interval '1 month' + interval 4 days,
    extract(hour from interval '26 hours'), date_part('month', interval '14 months ago'),
    epoch_us(interval '1 day'), epoch_ns(interval '1 microsecond'),
    interval (1+2) week, to_seconds(1.125)"
        ),
        [
            "3 months 11 days 04:48:00",
            "24:00:00",
            "15 days 12:00:00",
            "-1 month 4 days",
            "26",
            "-2",
            "86400000000",
            "1000",
            "21 days",
            "00:00:01.125"
        ]
    );
}

#[test]
fn typed_columns_group_on_duration_not_components() {
    let mut db = Session::default();
    db.execute("create table spans(i interval); insert into spans values ('1 month'), ('30 days'), ('720 hours'), ('31 days')").unwrap();
    let out = db
        .execute_one("select count(*) from spans group by i order by 1")
        .unwrap();
    assert_eq!(
        out.rows
            .iter()
            .map(|r| r[0].to_string())
            .collect::<Vec<_>>(),
        ["1", "3"]
    );
    assert_eq!(
        row(
            "select count(*) from (values (interval '1 month'), ('30 days')) t(i) where i = '720 hours'"
        ),
        ["2"]
    );
    assert!(
        db.execute_one("insert into spans values ('1 day'), ('not a duration')")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select count(*) from spans").unwrap().rows[0][0].to_string(),
        "4"
    );
}

#[test]
fn conversion_and_arithmetic_are_checked() {
    assert_eq!(row("select '1:1:1:'::interval"), ["01:01:01"]);
    for s in [
        "",
        "1 nonsense",
        "12:60",
        "1:1:60:",
        "2562047788:00:54.775808",
        "2147483648 months",
        "-2147483648 days ago",
        "9223372036854775807 microseconds 00:00:01",
        "1 day 2",
    ] {
        assert_eq!(
            row(&format!("select try_cast('{s}' as interval)")),
            ["NULL"]
        );
        assert!(
            Session::default()
                .execute_one(&format!("select '{s}'::interval"))
                .is_err()
        );
    }
    for expr in [
        "interval 5 day / 0",
        "-interval '-2147483648 months'",
        "interval '2147483647 days' + interval 1 day",
        "interval '1952257854 days 3 months' * 1.1",
        "timestamp 'infinity' - timestamp 'epoch'",
        "timestamp 'epoch' + interval '2147483647 months'",
        "interval '1 month' - date 'epoch'",
        "epoch_ns(interval '400 years')",
        "interval 1 day + 1",
        "interval 1 day < date 'epoch'",
    ] {
        assert!(
            Session::default()
                .execute_one(&format!("select {expr}"))
                .is_err(),
            "{expr}"
        );
    }
}

#[test]
fn described_interval_list_default_is_reusable_sql() {
    let mut db = Session::default();
    db.execute(
        "set variable v = [interval '1 month', interval '1 hour'];
         create table t(spans interval[] default getvariable('v'))",
    )
    .unwrap();
    let default = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    assert_eq!(
        row(&format!("select {default}, typeof({default})")),
        ["[1 month, '01:00:00']", "INTERVAL[]"]
    );
}

#[test]
fn restart_preserves_interval_list_defaults() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(id int, spans interval[] default [to_days(1), interval '1 hour']);
                insert into t(id) values (1)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute_one("insert into t(id) values (2)").unwrap();
    let out = db
        .execute_one("select spans, count(*) from t group by spans")
        .unwrap();
    assert_eq!(out.rows.len(), 1);
    assert_eq!(out.rows[0][0].to_string(), "[1 day, '01:00:00']");
    assert_eq!(out.rows[0][1].to_string(), "2");
}

#[test]
fn values_only_promote_later_bare_strings() {
    for sql in [
        "values ('1 day'), (interval '1 month')",
        "values (interval '1 month'), ('1 day'::varchar)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        row("values (interval '10 days'), ('2 days') order by 1 limit 1"),
        ["2 days"]
    );
}

#[test]
fn ordered_insert_uses_destination_type() {
    for typed in ["null::interval", "interval '3 years'"] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(i interval, s varchar);
            insert into t(s) values ('10 days'),('2d'),({typed}) order by 1 limit 1;
            insert into t(i) values ('10 days'),('2d'),({typed}) order by 1 limit 1;
            insert into t(s) values ('label'),({typed}) order by 1 desc limit 1"
        ))
        .unwrap();
        let rows = db.execute_one("select * from t").unwrap().rows;
        assert_eq!(rows[0][1].to_string(), "10 days");
        assert_eq!(rows[1][0].to_string(), "2 days");
        assert_eq!(rows[2][1].to_string(), "label");
    }
}

#[test]
fn date_part_accepts_plural_interval_units() {
    assert_eq!(
        row(
            "select date_part('seconds',interval '26 seconds'), extract(months from interval '14 months'), datepart('centuries', interval '300 years')"
        ),
        ["26", "2", "3"]
    );
}

#[test]
fn reject_unknown_unit_suffixes() {
    for part in ["weekofyears", "dayofmonths", "microsecondss", "centurys"] {
        assert!(
            Session::default()
                .execute_one(&format!("select date_part('{part}',date 'epoch')"))
                .is_err()
        );
        assert_eq!(
            row(&format!("select try_cast('1 {part}' as interval)")),
            ["NULL"]
        );
    }
}

#[test]
fn literal_qualifiers_leave_abbreviated_aliases() {
    let out = Session::default()
        .execute_one("select interval '1 day' c, interval '2 hrs' d, interval '3' days ms")
        .unwrap();
    assert_eq!(out.names, ["c", "d", "ms"]);
    assert_eq!(out.rows[0][0].to_string(), "1 day");
    assert_eq!(out.rows[0][2].to_string(), "3 days");
}

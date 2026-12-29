use pointer::Session;

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn parse_round_and_format_local_clock() {
    assert_eq!(
        row(
            "select timestamp 'epoch', '1969-12-31T23:59:59.999999Z'::timestamp::varchar,
        '2020-02-29 24:00'::datetime, timestamp '2000-12-31 23:59:59.9999995',
        timestamp '2000-01-01 01:02:03.1234565000+05:30',
        timestamp '2000-01-01 01:02:03.1234565001',
        timestamp '2000-01-01 01:02:03.1234575',
        timestamp '-1000-01-01 00:00:00.001000'"
        ),
        [
            "1970-01-01 00:00:00",
            "1969-12-31 23:59:59.999999",
            "2020-03-01 00:00:00",
            "2001-01-01 00:00:00",
            "2000-01-01 01:02:03.123456",
            "2000-01-01 01:02:03.123457",
            "2000-01-01 01:02:03.123458",
            "1001-01-01 (BC) 00:00:00.001"
        ]
    );
}

#[test]
fn finite_limits_do_not_alias_infinities() {
    let min = "290309-12-21 (BC) 19:59:05.224192";
    let max = "294247-01-10 04:00:54.775806";
    assert_eq!(row(&format!("select timestamp '{min}'::varchar::timestamp, timestamp '{max}',
        isfinite(timestamp '{min}'), isinf(date '-infinity'::timestamp),
        timestamp 'infinity'::date, year(timestamp 'inf'), try_cast(date '300000-01-01' as timestamp)")),
        [min,max,"true","true","infinity","NULL","NULL"]);
    for bad in [
        "290309-12-21 (BC) 19:59:05.224191",
        "290309-12-21 (BC) 19:59:05.224193",
        "294247-01-10 04:00:54.7758069",
        "1900-02-29",
        "2020-01-01 24:01",
        "2020-01-01 10:00:00+05:",
        "2020-01-01 10:00:00+24",
        "2020-01-01 10:00:00.é",
    ] {
        assert_eq!(
            row(&format!("select try_cast('{bad}' as timestamp)")),
            ["NULL"]
        );
        assert!(
            Session::default()
                .execute_one(&format!("select timestamp '{bad}'"))
                .is_err()
        );
    }
    assert!(
        Session::default()
            .execute_one(&format!(
                "select date_diff('microsecond', timestamp '{min}',timestamp '{max}')"
            ))
            .is_err()
    );
}

#[test]
fn calendar_boundaries_before_epoch() {
    assert_eq!(
        row(
            "select t::date, hour(t), minute(t), second(t), extract(milliseconds from t),
        microsecond(t), epoch(t), date_diff('second',t,timestamp 'epoch'),
        datediff('microsecond',date 'epoch',t),last_day(t)
        from (select timestamp '1969-12-31 23:59:59.999999' as t) a"
        ),
        [
            "1969-12-31",
            "23",
            "59",
            "59",
            "59999",
            "59999999",
            "-1e-6",
            "1",
            "-1",
            "1969-12-31"
        ]
    );
}

#[test]
fn mixed_temporal_types_and_atomic_inserts() {
    assert_eq!(
        row("select ifnull(date 'epoch',timestamp 'infinity'),
        coalesce(null::timestamp,'epoch'), timestamp 'epoch'=date 'epoch',
        '1970-01-01' < timestamp '1970-01-01 00:00:00.000001',
        typeof(case when true then timestamp 'epoch' else 'bad' end)"),
        [
            "1970-01-01 00:00:00",
            "1970-01-01 00:00:00",
            "true",
            "true",
            "TIMESTAMP"
        ]
    );
    let mut db = Session::default();
    db.execute(
        "create table events(t timestamp);
        insert into events values (date 'epoch'),('1970-01-01'),(null),('1969-12-31 23:59:59.9')",
    )
    .unwrap();
    assert!(
        db.execute_one("insert into events values ('epoch'),('bad')")
            .is_err()
    );
    let out = db
        .execute_one("select t,count(*) from events group by t order by t")
        .unwrap();
    assert_eq!(out.rows.len(), 3);
    assert_eq!(out.rows[0][0].to_string(), "1969-12-31 23:59:59.9");
    assert_eq!(out.rows[1][1].to_string(), "2");
    assert_eq!(out.rows[2][0].to_string(), "NULL");
}

#[test]
fn ordered_mixed_values_promote_before_comparing() {
    let mut db = Session::default();
    db.execute_one("create table t(a timestamp)").unwrap();
    db.execute_one(
        "insert into t values (timestamp 'epoch'),(date '1969-01-01') order by 1 limit 1",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select a from t").unwrap().rows[0][0].to_string(),
        "1969-01-01 00:00:00"
    );
    assert!(db.execute_one("insert into t values (date 'epoch'),(date '300000-01-01'),(timestamp 'epoch') order by 1").is_err());
    assert_eq!(
        row("select count(*) from (values (date 'epoch'),(timestamp 'epoch')) a(t) group by t"),
        ["2"]
    );
    for sql in [
        "select timestamp 'epoch' + 1",
        "select try_cast(1 as timestamp)",
        "select timestamp 'epoch' = 1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn sorting_does_not_change_direct_insert_casts() {
    let mut db = Session::default();
    db.execute_one("create table t(s varchar)").unwrap();
    for order in ["", " order by 1"] {
        db.execute_one(&format!(
            "insert into t values (date 'epoch'),(timestamp 'epoch'){order}"
        ))
        .unwrap();
    }
    let out = db
        .execute_one("select s,count(*) from t group by s order by s")
        .unwrap();
    assert_eq!(out.rows[0][0].to_string(), "1970-01-01");
    assert_eq!(out.rows[0][1].to_string(), "2");
}

#[test]
fn values_adopt_timestamp_only_for_bare_strings() {
    assert_eq!(
        row("select count(distinct d) from (values (date 'epoch'), ('epoch')) t(d)"),
        ["1"]
    );
    let mut db = Session::default();
    assert!(
        db.execute_one("values ('2001-02-01'),(timestamp 'epoch')")
            .is_err()
    );
    let out = db
        .execute_one("values (timestamp 'epoch'),('2001-02-01'),(null) order by 1")
        .unwrap();
    assert_eq!(out.rows[0][0].to_string(), "1970-01-01 00:00:00");
    assert_eq!(out.rows[1][0].to_string(), "2001-02-01 00:00:00");
    assert!(
        db.execute_one("values (timestamp 'epoch'), ('bad')")
            .is_err()
    );
    assert!(
        db.execute_one("values (timestamp 'epoch'), ('epoch'::varchar) order by 1")
            .is_err()
    );
}

#[test]
fn zone_names_preserve_local_time_and_offsets_require_two_digits() {
    assert_eq!(
        row("select timestamp '2001-02-03 04:05:06 Etc/GMT+5',
        timestamp '2001-02-03 04:05:06 Etc/GMT-3',
        try_cast('2001-02-03 04:05:06+5:30' as timestamp)"),
        ["2001-02-03 04:05:06", "2001-02-03 04:05:06", "NULL"]
    );
}

#[test]
fn union_validates_date_clocks_before_widening_to_midnight() {
    for clock in ["1:00:00", "12:00:00Z", "1:2 Z", "24:00:00Z"] {
        let sql = format!(
            "select max(d) from (values (date 'epoch'), ('2000-01-01 {clock}')
             union all select timestamp 'epoch') t(d)"
        );
        assert_eq!(row(&sql), ["2000-01-01 00:00:00"], "{clock}");
    }
}

#[test]
fn union_resolves_strings_at_the_final_values_precision() {
    let values = "values (date 'epoch'), ('1970-01-02 12:34:56')";
    let mut db = Session::default();
    db.execute_one("create table t(x timestamp)").unwrap();
    for (suffix, expected) in [
        ("", "1970-01-02 12:34:56"),
        (" union all select timestamp 'epoch'", "1970-01-02 00:00:00"),
        (
            ", (timestamp 'epoch') union all select timestamp 'epoch'",
            "1970-01-02 12:34:56",
        ),
    ] {
        db.execute_one(&format!("insert into t {values}{suffix}"))
            .unwrap();
        let out = db.execute_one("select max(x) from t").unwrap();
        assert_eq!(out.rows[0][0].to_string(), expected);
        db.execute_one("delete from t").unwrap();
    }
}

#[test]
fn union_promotes_dates_before_destination_casts() {
    let mut db = Session::default();
    db.execute_one("create table t(s varchar)").unwrap();
    for order in ["", " order by 1"] {
        db.execute_one(&format!(
            "insert into t select date 'epoch' union all select timestamp 'epoch'{order}"
        ))
        .unwrap();
    }
    let out = db
        .execute_one("select s,count(*) from t group by s")
        .unwrap();
    assert_eq!(out.rows.len(), 1);
    assert_eq!(out.rows[0][0].to_string(), "1970-01-01 00:00:00");
    assert_eq!(out.rows[0][1].to_string(), "4");
}

#[test]
fn restart_preserves_timestamp_list_defaults() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute("create table events(id int, times timestamp[] default [timestamp 'epoch',timestamp 'infinity']); insert into events(id) values (1)").unwrap();
    let mut db = db.restart().unwrap();
    db.execute_one("insert into events(id) values (2)").unwrap();
    let out = db
        .execute_one("select times, count(*) from events group by times")
        .unwrap();
    assert_eq!(out.rows.len(), 1);
    assert_eq!(
        out.rows[0][0].to_string(),
        "['1970-01-01 00:00:00', infinity]"
    );
    assert_eq!(out.rows[0][1].to_string(), "2");
}

#[test]
fn described_variable_list_default_is_reusable_sql() {
    let mut db = Session::default();
    db.execute(
        "set variable v = [[timestamp 'infinity', timestamp 'epoch'],[]];
        create table t(x timestamp[][] default getvariable('v'))",
    )
    .unwrap();
    let default = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    assert_eq!(
        row(&format!("select {default}, typeof({default})")),
        ["[[infinity, '1970-01-01 00:00:00'], []]", "TIMESTAMP[][]"]
    );
}

#[test]
fn zoned_offsets_shift_instants_but_not_plain_timestamps() {
    assert_eq!(
        row("select '2025-01-01T08:00:00+08'::timestamp,
            '2025-01-01T08:00:00+08'::timestamptz,
            timestamp with time zone '2024-03-01 00:00+05:41:16',
            timestamptz '2020-12-31 23:59:59.9999995-0215',
            timestamptz '1969-12-31 23:59:59.1234565-00:00:01',
            timestamptz '2000-01-01 24:00+01:30'::varchar"),
        [
            "2025-01-01 08:00:00",
            "2025-01-01 00:00:00+00",
            "2024-02-29 18:18:44+00",
            "2021-01-01 02:15:00+00",
            "1970-01-01 00:00:00.123456+00",
            "2000-01-01 22:30:00+00",
        ]
    );
}

#[test]
fn zoned_casts_and_calendar_use_utc() {
    assert_eq!(
        row("select typeof(t), epoch(t), hour(t), t::date, t::timestamp,
            t = date 'epoch', t = timestamp 'epoch', t = '1970-01-01 01:00+01',
            '1970-01-01 00:00Z' = t, t = timestamptz '1970-01-01 00:00 UTC',
            [t, date 'epoch', timestamp 'infinity'], timestamptz '-infinity',
            isinf(timestamptz 'inf'), null::timestamptz
            from (select cast('1969-12-31 19:00-05' as timestamp with time zone) as t) a"),
        [
            "TIMESTAMP WITH TIME ZONE",
            "0.0",
            "0",
            "1970-01-01",
            "1970-01-01 00:00:00",
            "true",
            "true",
            "true",
            "true",
            "true",
            "['1970-01-01 00:00:00+00', '1970-01-01 00:00:00+00', infinity]",
            "-infinity",
            "true",
            "NULL",
        ]
    );
}

#[test]
fn zoned_offsets_are_strict_and_cannot_overflow_or_create_infinity() {
    for suffix in [
        "+5",
        "+05:",
        "+05:30:",
        "+24",
        "-0060",
        "+01:60",
        "-01:02:60",
        "+05:30:1",
        "+053015",
        "+05:é",
        "+01junk",
        " Europe/Amsterdam",
    ] {
        let sql = format!("'2020-01-01 12:30:45{suffix}'");
        assert_eq!(
            row(&format!("select try_cast({sql} as timestamptz)")),
            ["NULL"]
        );
        assert!(
            Session::default()
                .execute_one(&format!("select {sql}::timestamptz"))
                .is_err()
        );
    }
    for value in [
        "294247-01-10 04:00:54.775806-01",
        "290309-12-21 (BC) 19:59:05.224192+01",
        "294247-01-10 04:00:53.775807-00:00:01",
        "290309-12-21 (BC) 19:59:06.224193+00:00:01",
    ] {
        assert_eq!(
            row(&format!("select try_cast('{value}' as timestamptz)")),
            ["NULL"]
        );
    }
}

#[test]
fn between_uses_one_instant_for_mixed_timestamp_bounds() {
    let mut db = Session::default();
    db.execute(
        "set variable lo = '2025-01-01 00:00';
        prepare p as select $1 between getvariable('lo') and timestamptz '2025-01-01 01:00'",
    )
    .unwrap();
    let out = db.execute_one("execute p('2025-01-01 08:00+08')").unwrap();
    assert_eq!(out.rows[0][0].to_string(), "true");
    assert_eq!(
        row(
            "select '2025-01-01 08:00+08' between timestamp '2025-01-01 07:00'
            and timestamptz '2025-01-01 01:00',
            '2025-01-01 08:00+08' between timestamptz '2025-01-01 00:00'
            and timestamp '2025-01-01 01:00'"
        ),
        ["false", "true"]
    );
    assert!(
        Session::default()
            .execute_one(
                "select 'epoch'::varchar between timestamp 'epoch' and timestamptz 'epoch'"
            )
            .is_err()
    );
}

#[test]
fn zoned_storage_groups_and_orders_by_instant() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table events(t timestamp with time zone);
        insert into events values ('1970-01-01 00:00'), ('1970-01-01 03:00+03'),
            ('1970-01-01 00:00+00:01'), (date 'epoch')",
    )
    .unwrap();
    let out = db
        .restart()
        .unwrap()
        .execute_one("select t,count(*) from events group by t order by t")
        .unwrap();
    assert_eq!(out.rows.len(), 2);
    assert_eq!(out.rows[0][0].to_string(), "1969-12-31 23:59:00+00");
    assert_eq!(out.rows[1][1].to_string(), "3");
}

#[test]
fn transaction_clock_is_captured_at_begin_and_is_connection_local() {
    let mut db = Session::default();
    let mut other = db.connect();
    for end in ["commit", "rollback"] {
        db.execute_one("begin").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let later = other.execute_one("select now()").unwrap();
        let first = db.execute_one("select current_timestamp").unwrap();
        let (pointer::Value::TimestampTz(start), pointer::Value::TimestampTz(after)) =
            (&first.rows[0][0], &later.rows[0][0])
        else {
            panic!("expected zoned timestamps");
        };
        assert!(start < after);
        let again = db.execute_one("select transaction_timestamp()").unwrap();
        assert_eq!(first.rows, again.rows);
        db.execute_one(end).unwrap();
        assert_ne!(first.rows, db.execute_one("select now()").unwrap().rows);
    }
}

#[test]
fn clock_aliases_and_column_precedence() {
    assert_eq!(
        row(
            "select typeof(now()), now() = current_timestamp, now() = transaction_timestamp(),
             now() = get_current_timestamp(), now()::timestamp = current_timestamp"
        ),
        ["TIMESTAMP WITH TIME ZONE", "true", "true", "true", "true"]
    );
    assert_eq!(
        row("select current_timestamp from (select 42 as current_timestamp) t"),
        ["42"]
    );
    for sql in [
        "select now(1)",
        "select current_timestamp()",
        "create table t(ts timestamp default now())",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn repeated_prepared_execution_samples_the_executing_transaction() {
    let mut db = Session::default();
    db.execute(
        "create table t(ts timestamp);
         prepare ins as insert into t values (now());
         prepare same as select $1 = now();
         execute ins",
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let out = db
        .execute(
            "begin; execute ins; insert into t select current_timestamp;
             execute ins; select count(distinct ts) from t; commit;
             execute same(now())",
        )
        .unwrap();
    assert_eq!(out[4].rows[0][0].to_string(), "2");
    assert_eq!(out[6].rows[0][0].to_string(), "true");
    std::thread::sleep(std::time::Duration::from_millis(2));
    db.execute_one("execute ins").unwrap();
    assert_eq!(
        db.execute_one("select count(distinct ts) from t")
            .unwrap()
            .rows[0][0]
            .to_string(),
        "3"
    );
}

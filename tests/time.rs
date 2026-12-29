use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn local_clock_casts_round_once_and_preserve_end_of_day() {
    assert_eq!(
        row("select time ' 1:2:3.400 ', '11:'::time, '11:11:'::time,
        '12:00:00.'::time, '11/11/11'::time, '01:02:03.1234565+05:30'::time::varchar,
        '01:02:03.1234565001'::time, '01:02:03.1234575Z'::time,
        '23:59:59.9999995'::time, time '24:00:00' > time '00:00'"),
        [
            "01:02:03.4",
            "11:00:00",
            "11:11:00",
            "12:00:00",
            "00:00:00",
            "01:02:03.123456",
            "01:02:03.123457",
            "01:02:03.123458",
            "24:00:00",
            "true"
        ]
    );
}

#[test]
fn malformed_clocks_fail_cast_but_null_only_the_bad_rows_in_try_cast() {
    for s in [
        "",
        "11",
        "11::",
        "11:11:A",
        "23:60",
        "23:59:60",
        "24:00:00.000001",
        "25:00",
        "12:00:00.1.",
        "12:00:00+16:00",
        "12:00:00+05:30xyz",
        "12:00:00 UTC",
        "12:00:00é",
    ] {
        let err = Session::default()
            .execute_one(&format!("select '{s}'::time"))
            .unwrap_err();
        assert!(err.contains("time field value out of range"), "{s}: {err}");
        assert_eq!(row(&format!("select try_cast('{s}' as time)")), ["NULL"]);
    }
    let out = Session::default()
        .execute_one("select try_cast(s as time) from (values ('x'),(NULL),('12:34:56')) t(s)")
        .unwrap();
    assert_eq!(out.rows[0], [Value::Null]);
    assert_eq!(out.rows[1], [Value::Null]);
    assert!(matches!(out.rows[2][0], Value::Time(_)));
}

#[test]
fn clock_arithmetic_wraps_without_date_carry_unless_combined_with_date() {
    assert_eq!(
        row("select time '23:59:59.999999' + interval (1) microsecond,
        time '0:0' - interval '1 microsecond', interval '2 months 3 days 25 hours' + time '02:00',
        date '2020-02-29' + time '24:00', time '0:0:0.000001' + date '1970-01-01',
        time '12:00' + null::interval"),
        [
            "00:00:00",
            "23:59:59.999999",
            "03:00:00",
            "2020-03-01 00:00:00",
            "1970-01-01 00:00:00.000001",
            "NULL"
        ]
    );
    for sql in [
        "select time '1:00' + 1",
        "select time '1:00' = date '1970-01-01'",
        "select year(time '12:00')",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn timestamp_clock_and_parts_are_local_even_before_epoch() {
    assert_eq!(
        row("select timestamp '1969-12-31 23:59:59.999999'::time,
        '2024-02-29 12:34:56.5'::time, extract(hour from time '24:00'),
        microsecond(time '1:2:3.000004'), time '1:00' = '01:00:00', '2:00' < time '10:00'"),
        [
            "23:59:59.999999",
            "12:34:56.5",
            "24",
            "3000004",
            "true",
            "true"
        ]
    );
}

#[test]
fn typed_keys_sort_group_join_and_survive_null_union() {
    let mut db = Session::default();
    db.execute("create table clocks(t time); insert into clocks values ('10:00'),('2:00'),('02:00:00'),(NULL)").unwrap();
    assert!(
        db.execute_one("insert into clocks values ('12:00'),('bad')")
            .is_err()
    );
    let groups = db
        .execute_one("select t, count(*) from clocks group by t order by t")
        .unwrap();
    assert_eq!(groups.rows.len(), 3);
    assert_eq!(groups.rows[0][0].to_string(), "02:00:00");
    assert_eq!(groups.rows[0][1].to_string(), "2");
    assert_eq!(groups.rows[2][0], Value::Null);
    let joined = db.execute_one("select t from clocks join (select timestamp '1969-12-31 10:00' as ts) s on t=ts::time union all select null").unwrap();
    assert_eq!(joined.rows.len(), 2);
    assert!(matches!(joined.rows[0][0], Value::Time(_)));
    assert_eq!(joined.rows[1][0], Value::Null);
}

#[test]
fn values_only_promote_later_bare_strings_to_time() {
    assert_eq!(
        row("values (time '10:00'), ('2:00') order by 1 limit 1"),
        ["02:00:00"]
    );
    for sql in [
        "values ('2:00'), (time '10:00')",
        "values (time '10:00'), ('2:00'::varchar)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn restart_preserves_time_list_defaults_and_group_keys() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table clocks(id int, t time[] default [time '24:00']);
                insert into clocks(id) values (1)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute_one("insert into clocks(id) values (2)").unwrap();
    let groups = db
        .execute_one("select t, count(*) from clocks group by t")
        .unwrap();
    assert_eq!(groups.rows.len(), 1);
    assert_eq!(groups.rows[0][0].to_string(), "['24:00:00']");
    assert_eq!(groups.rows[0][1].to_string(), "2");
    assert_eq!(
        db.execute_one("describe clocks").unwrap().rows[1][1].to_string(),
        "TIME[]"
    );
}

#[test]
fn ordered_insert_uses_destination_clock_before_limit() {
    let mut db = Session::default();
    db.execute(
        "create table t(i time);
        insert into t values (timestamp '2001-01-01 20:00'), (timestamp '2002-01-01 01:00')
        order by 1 limit 1",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select i from t").unwrap().rows[0][0].to_string(),
        "01:00:00"
    );
}

#[test]
fn timestamp_text_allows_whitespace_and_empty_fraction() {
    assert_eq!(
        row("select try_cast('2000-01-01\t12:34:56' as time),
                           '2000-01-01 12:34:56.'::time,
                           try_cast('2000-01-01 12:34:56.x' as time)"),
        ["12:34:56", "12:34:56", "NULL"]
    );
}

use pointer::Session;

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn calendar_round_trips_and_day_offsets() {
    assert_eq!(
        row("select null - date 'epoch', typeof(null - date 'epoch')"),
        ["NULL", "BIGINT"]
    );
    assert_eq!(row("select coalesce(null::date,'1970-1-1'), if(true,date 'epoch','invalid'),
        case when false then date 'epoch' else '2001-2-3' end, typeof(ifnull('epoch',date 'epoch'))"),
        ["1970-01-01","1970-01-01","2001-02-03","DATE"]);
    assert!(
        Session::default()
            .execute_one("select coalesce(null::date,'epoch'::varchar)")
            .is_err()
    );
    assert_eq!(
        row("select nullif(date 'epoch','1970-01-01'),nullif('1970-01-01',date 'epoch')"),
        ["NULL", "NULL"]
    );
    assert_eq!(
        row(
            "select date 'epoch', 1 + date '1999-12-31', date '2000-03-01' - 1,
             date '1900-02-28' + 1, date '0001-01-01' - 1,
             '-0043-03-15'::date::varchar, year(date '0044-03-15 (bc)'),
             typeof(date 'epoch' + 1), typeof(date 'epoch' - date 'epoch'),
             date '5881580-07-10' - date '-5877641-06-25'"
        ),
        [
            "1970-01-01",
            "2000-01-01",
            "2000-02-29",
            "1900-03-01",
            "0001-12-31 (BC)",
            "0044-03-15 (BC)",
            "-43",
            "DATE",
            "BIGINT",
            "4294967292"
        ]
    );
    assert_eq!(
        row(
            "select make_date(-2147483648)::varchar::date, make_date(0,2,29),
            '2020-01-01 24:00:00'::date, '2000/2/29'::date,
            date 'infinity' + 1, isinf(date '-infinity'), isfinite(date 'epoch'),
            year(date 'infinity'), date 'epoch' + null"
        ),
        [
            "5877642-06-23 (BC)",
            "0001-02-29 (BC)",
            "2020-01-01",
            "2000-02-29",
            "infinity",
            "true",
            "true",
            "NULL",
            "NULL"
        ]
    );
}

#[test]
fn invalid_inputs_do_not_wrap_or_alias_infinities() {
    for text in [
        "1900-02-29",
        "0000-01-01 (BC)",
        "-1-01-01 (BC)",
        "2000/1-1",
        "5877642-06-24 (BC)",
        "5881580-07-11",
        "2010-01-01 junk",
        "2010-01-01 NOT-A-DATE",
        "2010-01-01 10:30:00-bad",
        "2010-01-01 24:01:00",
        "9223372036854775808-01-01",
        "é-01-01",
    ] {
        assert_eq!(row(&format!("select try_cast('{text}' as date)")), ["NULL"]);
        assert!(
            Session::default()
                .execute_one(&format!("select date '{text}'"))
                .is_err()
        );
    }
    for expr in [
        "date '5881580-07-10' + 1",
        "date '-5877641-06-25' - 2",
        "make_date(-2147483648) + 0",
        "date 'epoch' * 2",
        "date 'epoch' + date 'epoch'",
        "date 'epoch' + 1::bigint",
        "date 'epoch' - (-2147483648)",
        "date_diff('microsecond',date '-290000-01-01',date '290000-01-01')",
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
fn iso_weeks_and_boundaries() {
    assert_eq!(
        row(
            "select extract(week from date '2021-01-01'), isoyear(date '2021-01-01'),
        yearweek(date '-5877641-06-25'), date_part('doy', date '2000-12-31'),
        last_day(date '2024-02-01'), datediff('month', date '2023-12-31',date '2024-01-01'),
        date_diff('week',date '5881580-07-10',date '-5877641-06-25')"
        ),
        [
            "53",
            "2020",
            "-587764126",
            "366",
            "2024-02-29",
            "1",
            "-613566756"
        ]
    );
}

#[test]
fn dates_are_typed_keys_and_failed_inserts_are_atomic() {
    let mut s = Session::default();
    assert!(
        s.execute_one("values ('2001-01-01'), ('bad'), (date 'epoch') order by 1")
            .is_err()
    );
    assert!(
        s.execute_one("select date_diff('era', null::date, null::date)")
            .is_err()
    );
    s.execute_one("create table t(d date)").unwrap();
    s.execute_one("insert into t values (null),('2001-01-01'),('0001-01-01 (BC)'),('2001-1-1')")
        .unwrap();
    assert!(
        s.execute_one("insert into t values ('2000-01-01'), ('2001-02-29')")
            .is_err()
    );
    let out = s
        .execute_one("select d, count(*) from t where d < '2002-01-01' group by d order by d")
        .unwrap();
    assert_eq!(out.rows.len(), 2);
    assert_eq!(out.rows[0][0].to_string(), "0001-01-01 (BC)");
    assert_eq!(out.rows[1][1].to_string(), "2");
    let out = s
        .execute_one("select count(distinct d), min(d), max(d) from t")
        .unwrap();
    assert_eq!(
        out.rows[0]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["2", "0001-01-01 (BC)", "2001-01-01"]
    );
}

#[test]
fn calendar_defaults_and_typed_dates_survive_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table events(id int, d date default last_day(make_date(2024,2,1)),
         n bigint default date_diff('day', date 'epoch', date '1970-01-04'),
         y bigint default extract(isoyear from date '2021-01-01'));
         insert into events(id) values (1)",
    )
    .unwrap();
    let schema = db.execute_one("describe events").unwrap().rows;
    assert_eq!(schema[1][1].to_string(), "DATE");
    let mut db = db.restart().unwrap();
    assert_eq!(db.execute_one("describe events").unwrap().rows, schema);
    db.execute_one("insert into events(id) values (2)").unwrap();
    let out = db
        .execute_one("select d, min(n), min(y), count(*) from events group by d")
        .unwrap();
    assert_eq!(out.rows.len(), 1);
    assert_eq!(
        out.rows[0]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["2024-02-29", "3", "2020", "2"]
    );
}

#[test]
fn described_calendar_default_keeps_variable_date_typed() {
    let mut db = Session::default();
    db.execute(
        "set variable dt = date '2024-02-01';
         create table t(d date default last_day(getvariable('dt')))",
    )
    .unwrap();
    let default = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    assert_eq!(row(&format!("select {default}")), ["2024-02-29"]);
}

#[test]
fn calendar_calls_bind_visible_aliases() {
    assert_eq!(
        row("select date 'epoch' as d qualify row_number() over () = 1 and year(d) = 1970"),
        ["1970-01-01"]
    );
}

#[test]
fn date_cast_validates_unpadded_clocks_and_utc_suffixes() {
    for clock in [
        "1:00:00",
        "12:00:00Z",
        "1:2:3.456Z",
        "1:2 Z",
        "0000000001:02",
        "24:00:00Z",
        "1:",
        "1:2:",
        "1:2:3.Z",
    ] {
        let sql = format!("select '2000-01-01 {clock}'::date");
        assert_eq!(row(&sql), ["2000-01-01"], "{clock}");
    }
    for clock in [
        "1::3",
        ":00:00",
        "00000000001:00",
        "1:002",
        "1:2:003",
        "25:00Z",
        "1:60:00Z",
        "1:00:60Z",
        "24:00:00.1Z",
        "12:00:00ZZ",
        "12:00:00Zx",
        "12:00:00z",
        "1:2:.3Z",
        "1:02:03+01:60",
        "1:02:03-24:00",
        "1:02:03+01:02:60",
        "1:02:03+0160",
        "1:02:03+010203",
    ] {
        let text = format!("2000-01-01 {clock}");
        assert_eq!(
            row(&format!("select try_cast('{text}' as date)")),
            ["NULL"],
            "{clock}"
        );
        assert!(
            Session::default()
                .execute_one(&format!("select '{text}'::date"))
                .is_err(),
            "{clock}"
        );
    }
}

#[test]
fn numeric_finiteness_distinguishes_nan_from_infinity() {
    for ty in ["float", "double"] {
        let sql = format!(
            "select isfinite(x), isinf(x) from (values
                ('NaN'::{ty}), ('inf'::{ty}), ('-inf'::{ty}), (-0.0::{ty}), (NULL)) t(x)"
        );
        let rows = Session::default().execute_one(&sql).unwrap().rows;
        use pointer::Value::{Bool, Null};
        assert_eq!(
            rows,
            [
                vec![Bool(false), Bool(false)],
                vec![Bool(false), Bool(true)],
                vec![Bool(false), Bool(true)],
                vec![Bool(true), Bool(false)],
                vec![Null, Null],
            ]
        );
    }
    assert_eq!(
        row("select isfinite(1), isinf(1.2), isfinite(2::bignum), typeof(isinf(NULL))"),
        ["true", "false", "true", "BOOLEAN"]
    );
    for sql in ["select isfinite(true)", "select isinf('inf'::varchar)"] {
        assert!(Session::default().execute_one(sql).is_err());
    }
}

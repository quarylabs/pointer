use pointer::Session;

#[test]
fn truncation_calendar_boundaries() {
    assert_eq!(
        row("select typeof(date_trunc('year', date 'epoch')),
        typeof(date_trunc('day', null::timestamp)),
        date_trunc('week', date '2021-01-03'), date_trunc('isoyear', date '2021-01-03'),
        date_trunc('isoyear', date '2021-01-04'), date_trunc('quarter', date '2020-02-29'),
        date_trunc('month', date '2020-02-29'), date_trunc('DOW', timestamp '2020-02-29 23:59:59'),
        date_trunc('century', date '1999-12-31'), date_trunc('millennium', date '2000-01-01')"),
        [
            "TIMESTAMP",
            "TIMESTAMP",
            "2020-12-28 00:00:00",
            "2019-12-30 00:00:00",
            "2021-01-04 00:00:00",
            "2020-01-01 00:00:00",
            "2020-02-01 00:00:00",
            "2020-02-29 00:00:00",
            "1900-01-01 00:00:00",
            "2000-01-01 00:00:00"
        ]
    );
}

#[test]
fn truncation_clock_and_nulls() {
    // DuckDB folds a single VALUES row to a constant unit before evaluation.
    assert_eq!(
        row(
            "select date_trunc(p, date 'infinity'), date_trunc(p, timestamp '-infinity')
            from (values ('era'), ('day')) v(p) limit 1"
        ),
        ["infinity", "-infinity"]
    );
    assert_eq!(
        row(
            "select date_trunc('unknown', null::date), date_trunc(NULL, 'bad'::date),
            typeof(date_trunc('unknown', NULL::timestamp))"
        ),
        ["NULL", "NULL", "TIMESTAMP"]
    );
    assert_eq!(
        row("select date_trunc('hour', t), date_trunc('minute', t),
        date_trunc('epoch', t), date_trunc('ms', t), date_trunc('microseconds', t),
        date_trunc(p, t), date_trunc(NULL::varchar, t), date_trunc(p, null::date),
        date_trunc('week', date '-infinity'), date_trunc(p, timestamp 'infinity')
        from (values (timestamp '1969-12-31 23:59:59.999987','day')) v(t,p)"),
        [
            "1969-12-31 23:00:00",
            "1969-12-31 23:59:00",
            "1969-12-31 23:59:59",
            "1969-12-31 23:59:59.999",
            "1969-12-31 23:59:59.999987",
            "1969-12-31 00:00:00",
            "NULL",
            "NULL",
            "-infinity",
            "infinity"
        ]
    );
}

#[test]
fn truncation_distinguishes_constant_sources_from_dynamic_units() {
    let mut db = Session::default();
    for sql in [
        "select date_trunc(p, date 'infinity') from (values ('era')) v(p)",
        "select datetrunc(lower(p), d) from (values ('TIMEZONE', timestamp '-infinity')) v(p,d)",
        "select date_trunc(p, date 'infinity') from (select 'era') v(p)",
        "select date_trunc(p, date 'infinity') from (select 'era' p, row_number() over () r) v",
        "select date_trunc(p, date 'infinity') from (select min('era') p) v",
        "select date_trunc(p, date 'infinity') from (select p from (values ('era')) v(p)) t",
        "select p from (values ('era')) v(p) qualify row_number() over () = 1 and date_trunc(p,date 'infinity') = timestamp 'infinity'",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .contains("Specifier type not implemented")
        );
    }
    assert_eq!(
        row("select date_trunc(p,d) from (values ('era',null::date)) v(p,d)"),
        ["NULL"]
    );
    for clause in ["where false", "limit 0"] {
        let sql =
            format!("select date_trunc(p, date 'infinity') from (values ('era')) v(p) {clause}");
        assert!(db.execute_one(&sql).unwrap().rows.is_empty());
    }
    assert_eq!(
        row(
            "select date_trunc(p,date 'infinity') from (select p from (values ('era'),('day')) v(p) limit 1) t"
        ),
        ["infinity"]
    );
    assert!(db.execute_one("select * from (select date_trunc(p,date 'infinity') from (values ('era')) v(p)) t limit 0").unwrap().rows.is_empty());
    assert!(
        db.execute_one("select * from (select missing from (values ('era')) v(p)) t limit 0")
            .is_err()
    );
    db.execute("create table units(p varchar); insert into units values ('era')")
        .unwrap();
    let out = db
        .execute_one("select date_trunc(p, date 'infinity') from units")
        .unwrap();
    assert_eq!(out.rows[0][0].to_string(), "infinity");
}

#[test]
fn truncation_errors() {
    for expr in ["date_trunc(null,d)", "date_trunc(p,null::date)"] {
        let sql = format!("select {expr} from (values (1,date 'epoch','day')) t(k,d,p) group by k");
        assert!(Session::default().execute_one(&sql).is_err());
    }
    for sql in [
        "select date_trunc('duck'::varchar, date 'epoch') where false",
        "select date_trunc(p, date 'epoch') from (values ('duck')) v(p)",
    ] {
        let err = Session::default().execute_one_detailed(sql).unwrap_err();
        assert_eq!(
            err.numeric_diagnostic(),
            Some((
                "Conversion Error",
                "extract specifier \"duck\" not recognized"
            ))
        );
    }
    for sql in [
        "select date_trunc('era',date 'epoch')",
        "select date_trunc(lower('ERA'), date 'infinity')",
        "select date_trunc(lower('BAD'), date 'epoch') where false",
        "select date_trunc(p,date 'epoch') from (values ('era')) v(p)",
        "select date_trunc(p,date 'infinity') from (values ('bad')) v(p)",
        "select date_trunc(1,date 'epoch')",
        "select date_trunc('day',1)",
        "select date_trunc('week',date '-5877641-06-25')",
        "select date_trunc('hour',timestamp '290309-12-21 (BC) 19:59:05.224194')",
        "select date_trunc('day',date '300000-01-01')",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn ordered_calendar_fields() {
    assert_eq!(
        row("select date_part(['year',],date 'epoch')"),
        ["{'year': 1970}"]
    );
    assert_eq!(row("select datepart(['Day','month','year'],date '2000-02-29'),
        date_part(['year','month','day'],d) <> {'year':year(d),'month':month(d),'day':dayofmonth(d)},
        date_part(['year','epoch'],d).year, typeof(date_part(['epoch','julian'],d)),
        date_part(['epoch','julian'],d)
        from (values (date 'epoch')) t(d)"),
        ["{'Day': 29, 'month': 2, 'year': 2000}", "false","1970","STRUCT(epoch DOUBLE, julian DOUBLE)", "{'epoch': 0.0, 'julian': 2440588.0}"]);
    assert_eq!(
        row(
            "select date_part(['year'],null::date),date_part(['year','week'],date '-infinity'),
        datepart(['hour','minute'],timestamp '2024-12-31 03:17:00'),
        date_part(['isoyear','week','yearweek'],date '5877642-06-25 (BC)')"
        ),
        [
            "NULL",
            "{'year': NULL, 'week': NULL}",
            "{'hour': 3, 'minute': 17}",
            "{'isoyear': -5877641, 'week': 26, 'yearweek': -587764126}"
        ]
    );
    for list in ["[]", "['year','YEAR']", "[NULL]", "['bad']", "[year(d)]"] {
        assert!(
            Session::default()
                .execute_one(&format!(
                    "select date_part({list},d) from (values (date 'epoch')) t(d)"
                ))
                .is_err()
        );
    }
}

#[test]
fn week_formats_and_names() {
    assert_eq!(
        row(
            "select strftime(date 'epoch','%Y'::varchar),strftime(cast('%A' as varchar), date 'epoch'),strftime(date 'epoch', NULL::varchar)"
        ),
        ["1970", "Thursday", "NULL"]
    );
    assert_eq!(
        row(
            "select strftime('%Y',date '-infinity'),strftime(date 'epoch',NULL),strftime('%A',date 'epoch')"
        ),
        ["-infinity", "NULL", "Thursday"]
    );
    assert_eq!(
        row("select dayname(date 'epoch'), monthname(date '2000-02-29'),
        strftime(date '2024-12-30','%Y %G %V %U %W %j %%'),
        strftime(date '0000-01-01','%Y %G %V'),
        strftime(timestamp '12345-06-01 10:20:30','%G-%m-%d %H:%M:%S'),
        strftime(date '5877642-06-25 (BC)','%U %W %V')"),
        [
            "Thursday",
            "February",
            "2024 2025 01 52 53 365 %",
            "0000 -1 52",
            "12345-06-01 10:20:30",
            "25 25 26"
        ]
    );
    assert!(
        Session::default()
            .execute_one("select strftime(NULL::date,'%?')")
            .is_err()
    );
}

#[test]
fn iso_date_input_still_validates_fields() {
    for date in [
        "0001-01-01",
        "1970-01-01",
        "9999-12-31",
        "12345-01-02",
        "infinity",
        "0044-03-15 (BC)",
    ] {
        assert_eq!(
            row(&format!(
                "select date '{date}'::varchar, date '{date}'::varchar::date"
            )),
            [date, date]
        );
    }
    assert_eq!(row("select date '2021-02-3 '"), ["2021-02-03"]);
    assert_eq!(
        row(
            "select try_cast('1900-02-29' as date), try_cast('2000-0x-29' as date),
        date '-012-01-01', date '2000-02-29'::varchar::date"
        ),
        ["NULL", "NULL", "0013-01-01 (BC)", "2000-02-29"]
    );
}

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
fn calendar_projection_equality() {
    assert_eq!(
        row("select (year(a), month(a)) = (year(b), month(b)),
             (day(a), month(a)) <> (day(b), month(b)),
             (hour(a), second(a)) = (hour(b), second(b)),
             (year(a), month(b)) = (year(b), month(a)),
             date_part(['year','month'], a) = {'year':year(b),'month':month(b)}
             from (values (date '2024-02-29', timestamp '2024-02-28 13:00:00')) t(a,b)"),
        ["true", "true", "false", "true", "true"]
    );
    assert_eq!(
        row("select date_part(['year'],a) = {'year':year(b)},
             (year(a),month(a)) = (year(b),month(b)),
             date_part(['epoch'],b) <> {'epoch':epoch(a)},
             date_part(['year'],b) = date_part(['year'],a)
             from (values (null::date, date 'infinity')) t(a,b)"),
        ["NULL", "true", "false", "NULL"]
    );
}

#[test]
fn canonical_date_casts_preserve_column_values() {
    for input in [
        "0001-12-31 (BC)",
        "infinity",
        "-infinity",
        "2000-02-29",
        "5877642-06-23 (BC)",
        "5881580-07-10",
    ] {
        assert_eq!(
            row(&format!(
                "select d::varchar::date, date '{}'::varchar::date from (values (date '{}')) t(d)",
                input, input
            )),
            [input, input]
        );
    }
    assert_eq!(
        row("select d::varchar::date from (values (null::date)) t(d)"),
        ["NULL"]
    );
}

#[test]
fn make_from_calendar_components() {
    assert_eq!(
        row(
            "select make_date(year(a),month(a),day(a)), make_date(year(a),1,2),
        make_date(year(b),1,1), make_date(year(c),month(a),day(a))
        from (values (date '2000-02-29',date 'infinity',null::date)) t(a,b,c)"
        ),
        ["2000-02-29", "2000-01-02", "NULL", "NULL"]
    );
    assert!(
        Session::default()
            .execute_one("select make_date(year(a),2,29) from (values (date '1900-03-01')) t(a)")
            .is_err()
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
fn calendar_struct_and_format_defaults_round_trip() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(p struct(YEAR bigint,weekday bigint) default date_part(['YEAR','weekday'], date 'epoch'),
         f varchar default strftime(date 'epoch', 'it''s %Y'),
         n varchar default strftime(date 'epoch', NULL),
         d varchar default dayname(date 'epoch'), m varchar default monthname(date 'epoch'))",
    ).unwrap();
    let mut db = db.restart().unwrap();
    let defaults = db
        .execute_one("describe t")
        .unwrap()
        .rows
        .into_iter()
        .map(|column| column[4].to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        row(&format!("select {}", defaults.join(", "))),
        [
            "{'YEAR': 1970, 'weekday': 4}",
            "it's 1970",
            "NULL",
            "Thursday",
            "January"
        ]
    );
}

#[test]
fn calendar_calls_bind_visible_aliases() {
    assert_eq!(
        row(
            "select date '2024-02-29' as d, 'month' as u qualify row_number() over () = 1 and date_trunc(u, d) = timestamp '2024-02-01'"
        ),
        ["2024-02-29", "month"]
    );
    assert_eq!(
        row("select date 'epoch' as d qualify row_number() over () = 1 and year(d) = 1970"),
        ["1970-01-01"]
    );
}

#[test]
fn truncation_defaults_round_trip() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(d timestamp default date_trunc('month', date '2024-02-29'),
        n timestamp default date_trunc(NULL, date 'epoch'))",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    let schema = db.execute_one("describe t").unwrap().rows;
    assert_eq!(
        row(&format!("select {}, {}", schema[0][4], schema[1][4])),
        ["2024-02-01 00:00:00", "NULL"]
    );
}

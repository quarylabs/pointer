use pointer::Session;

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn parses_visible_aliases() {
    assert_eq!(
        row(
            "select '2024' as y qualify row_number() over () = 1 and strptime(y, '%Y') is not null"
        ),
        ["2024"]
    );
}

#[test]
fn preserves_defaults_after_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute_one(
        "create table events(id int,
        ts timestamp default strptime('2024''060', ['%x', '%Y''%j']),
        missing timestamp default try_strptime('bad', '%Y'))",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute_one("insert into events(id) values (1)").unwrap();
    let out = db.execute_one("select ts, missing from events").unwrap();
    assert_eq!(out.rows[0][0].to_string(), "2024-02-29 00:00:00");
    assert_eq!(out.rows[0][1].to_string(), "NULL");
}

#[test]
fn parses_dates_clocks_names_and_literals() {
    assert_eq!(
        row(
            "select STRPTIME('  20240229  12:3:5.01 am ', '%Y%m%d %I:%M:%S.%f %p'),
            strptime('mON 30, June 2003, 7:03:10 pm', '%a %-d, %B %Y, %-I:%M:%S %p'),
            strptime('Saturday 5 Sep 69', '%A %d %h %y'),
            strptime('68年9月1日%', '%y年%m月%d日%%'),
            strptime('2000-02-29 23:59:59.123456', '%c.%f'),
            strptime('12:00:00.3 PM', '%T.%g %p')"
        ),
        [
            "2024-02-29 00:03:05.01",
            "2003-06-30 19:03:10",
            "1969-09-05 00:00:00",
            "2068-09-01 00:00:00",
            "2000-02-29 23:59:59.123456",
            "1900-01-01 12:00:00.3"
        ]
    );
}

#[test]
fn resolves_day_and_week_offsets() {
    assert_eq!(
        row(
            "select strptime('366 2020', '%j %Y'), strptime('2021-0-5', '%Y-%U-%w'),
            strptime('2021-19-4', '%Y-%W-%w'), strptime('2020-53-5', '%G-%V-%u'),
            strptime('2021-05-12 19-4', '%Y-%m-%d %V-%u'),
            strptime('2024-060 Feb', '%Y-%j %b'), strptime('2020-53-5 January', '%G-%V-%u %B')"
        ),
        [
            "2020-12-31 00:00:00",
            "2021-01-01 00:00:00",
            "2021-05-13 00:00:00",
            "2021-01-01 00:00:00",
            "2021-05-12 00:00:00",
            "2024-02-29 00:00:00",
            "2021-01-01 00:00:00"
        ]
    );
}

#[test]
fn only_try_swallows_parse_failures() {
    for (s, fmt) in [
        ("2022-02-29", "%x"),
        ("2024/01/01", "%x"),
        ("2021 366", "%Y %j"),
        ("2024", "%Y-"),
        ("2024xyz", "%Y"),
        ("2024 1", "%Y"),
        ("epochx", "%Y"),
        ("infinity trailing", "%Y"),
        ("202411", "%Y %m"),
        ("", "%m"),
        ("00", "%d"),
        ("13", "%m"),
        ("24", "%H"),
        ("0", "%I"),
        ("60", "%M"),
        ("60", "%S"),
        ("1234567", "%f"),
        ("1234", "%g"),
        ("Jüne", "%B"),
        ("Mänday", "%A"),
        ("10 äm", "%I %p"),
        ("2024 01 2 3", "%G %V %u %u"),
        ("2024 2023", "%G %G"),
        ("01 01", "%V %W"),
        ("2024 01", "%Y %V"),
        ("2024 001", "%G %j"),
        ("0", "%V"),
        ("8", "%u"),
        ("7", "%w"),
    ] {
        let args = format!("('{s}', '{fmt}')");
        assert!(
            Session::default()
                .execute_one(&format!("select strptime{args}"))
                .is_err(),
            "{args}"
        );
        assert_eq!(
            row(&format!("select try_strptime{args}")),
            ["NULL"],
            "{args}"
        );
    }
}

#[test]
fn validates_all_formats_before_evaluation() {
    for fmt in [
        "''",
        "'%'",
        "'%-'",
        "'%q'",
        "'%-Y'",
        "'%z'",
        "'%n'",
        "'%Z'",
        "[]",
        "['%Y','%q']",
        "['%Y',NULL]",
        "[1]",
        "['%Y',['%m']]",
        "1",
    ] {
        for func in ["strptime", "try_strptime"] {
            let sql = format!("select {func}(NULL, {fmt})");
            assert!(Session::default().execute_one(&sql).is_err(), "{sql}");
        }
    }
    for sql in [
        "select try_strptime('2024', fmt) from (values ('%Y')) t(fmt)",
        "select try_strptime(2024, '%Y')",
        "select try_strptime('2024', ['%Y','%'])",
        "select strptime('bad', ['%Y','%m'])",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn format_lists_restart_and_preserve_first_success_per_row() {
    let out = Session::default()
        .execute_one(
            "select try_strptime(s, ['%Y','%d/%m/%Y','%m/%d/%Y','%x']) from
        (values ('01/02/2020'), ('10/28/1910'), ('2024-02-29'), ('bad'), (NULL)) t(s)",
        )
        .unwrap();
    assert_eq!(
        out.rows
            .iter()
            .map(|r| r[0].to_string())
            .collect::<Vec<_>>(),
        [
            "2020-02-01 00:00:00",
            "1910-10-28 00:00:00",
            "2024-02-29 00:00:00",
            "NULL",
            "NULL"
        ]
    );
    assert_eq!(
        row("select strptime('2020-02-29', list_value('%Y','%x')),
        typeof(try_strptime('bad', '%x')), strptime(NULL, '%Y'), try_strptime('', NULL),
        strptime(' EpoCh ', '%Y'), try_strptime('INFINITY', '%x'), strptime('-Infinity', '%x')"),
        [
            "2020-02-29 00:00:00",
            "TIMESTAMP",
            "NULL",
            "NULL",
            "1970-01-01 00:00:00",
            "infinity",
            "-infinity"
        ]
    );
}

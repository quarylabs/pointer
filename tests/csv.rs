use pointer::{Session, Value::*};

fn csv(text: &'static str) -> Session {
    Session::with_csv_reader(move |_| Ok(text.to_owned()))
}

#[test]
fn custom_quotes_drive_detection_and_null_handling() {
    let sql = "from read_csv_auto('test', header=false, quote='''', nullstr='NA', allow_quoted_nulls=false)";
    for (input, first) in [
        ("  'a;''b,\r\nc'  |'NA'\r'd'|NA\r\n", "c'  "),
        (" 'a;''b,\r\nc'  |'NA'\r'd'|NA\r\n", "a;'b,\r\nc"),
    ] {
        assert_eq!(
            csv(input).execute_one(sql).unwrap().rows,
            vec![
                vec![Text(first.into()), Text("NA".into())],
                vec![Text("d".into()), Null],
            ]
        );
    }
}

#[test]
fn distinct_escape_only_consumes_inside_quotes() {
    let out = csv("\"a]\",b]]c]z\";]x\r\n\"]\"bla]\"\";x\"y")
        .execute_one("from read_csv('test', escape=']', header=false, new_line='\\r\\n')")
        .unwrap();
    assert_eq!(
        out.rows,
        vec![
            vec![Text("a\",b]cz".into()), Text("]x".into())],
            vec![Text("\"bla\"".into()), Text("x\"y".into())],
        ]
    );
}

#[test]
fn disabled_markers_and_reassigned_delimiter() {
    let out = csv("\"x\",y\n")
        .execute_one("from read_csv('test', header=false, quote='', escape='')")
        .unwrap();
    assert_eq!(out.rows, vec![vec![Text("\"x\"".into()), Text("y".into())]]);
    let out = csv("'a\"b'\"'c\\d'\r")
        .execute_one("from read_csv('test', header=false, delim='\"', escape='', quote='''', new_line='\\r')")
        .unwrap();
    assert_eq!(
        out.rows,
        vec![vec![Text("a\"b".into()), Text("c\\d".into())]]
    );
}

#[test]
fn quoted_schema_and_escaped_line_breaks() {
    let out = csv("1\t~a\\~b\\\\c\\\r\nd~\n2\t~~")
        .execute_one(r"from read_csv('test', auto_detect=false, columns={'id':'int','s':'varchar'}, sep='\t', quote='~', escape='\', new_line='\n')")
        .unwrap();
    assert_eq!(
        out.rows,
        vec![vec![Int(1), Text("a~b\\c\r\nd".into())], vec![Int(2), Null],]
    );
}

#[test]
fn invalid_dialects_fail_before_reading() {
    for options in [
        "quote='xx'",
        "escape='é'",
        "quote=1",
        "escape=true",
        "quote='\n'",
        "escape='\r'",
        "quote='|', sep='|'",
        "delim=';', escape=';'",
        "quote='a', quote='b'",
        "escape='', escape=''",
        "new_line='x'",
    ] {
        let mut db = Session::with_csv_reader(|_| panic!("read before validation"));
        assert!(
            db.execute_one(&format!("from read_csv('test', {options})"))
                .is_err(),
            "{options}"
        );
    }
}

#[test]
fn malformed_custom_records_abort_the_whole_scan() {
    for text in [
        "ok\n~open",
        "ok\n~end!",
        "ok\n~a!~",
        "ok\n~a~x",
        "ok\n~a~~b~",
        "ok\r\n~x~",
        "ok\n~x~,",
    ] {
        let mut db = csv(text);
        assert!(db.execute_one("create table t as from read_csv('test', header=false, quote='~', escape='!', new_line='\\n')").is_err(), "{text:?}");
        assert!(db.execute_one("select * from t").is_err());
    }
    assert!(
        csv("\"a\"\"b\"")
            .execute_one("from read_csv('test', escape='')")
            .is_err()
    );
}

#[test]
fn skipped_ctas_still_checks_auto_detected_width() {
    let mut db = csv("1\n2\n");
    db.execute_one("create table t(i int)").unwrap();
    let sql = "create table if not exists t as from read_csv('test', columns={'i':'int','j':'int'}, header=false";
    assert!(db.execute_one(&format!("{sql})")).is_err());
    db.execute_one(&format!("{sql}, auto_detect=false)"))
        .unwrap();
}

#[test]
fn skipped_ctas_binds_declared_columns_without_converting_csv_rows() {
    let mut db = csv("bad\n");
    db.execute_one("create table t(i int)").unwrap();
    let source = "read_csv('test', columns={'i':'int'}, auto_detect=false)";
    let skipped = "create table if not exists t as select";
    db.execute_one(&format!("{skipped} i from {source}"))
        .unwrap();
    assert!(
        db.execute_one(&format!("{skipped} missing from {source}"))
            .is_err()
    );
    assert!(db.execute_one(&format!("from {source}")).is_err());
}

#[test]
fn temporary_databases_keep_the_host_reader_across_restart() {
    let sql = "from read_csv('test') select distinct id where id > 1";
    let mut db = csv("id\n1\n2\n2").load_temporary().unwrap();
    assert_eq!(db.execute_one(sql).unwrap().rows, vec![vec![Int(2)]]);
    let mut reopened = db.restart().unwrap();
    assert_eq!(reopened.execute_one(sql).unwrap().rows, vec![vec![Int(2)]]);
    assert!(
        Session::default()
            .load_temporary()
            .unwrap()
            .restart()
            .unwrap()
            .execute_one(sql)
            .is_err()
    );
}

#[test]
fn matching_varchar_names_override_castability() {
    let sql = "from read_csv('test', columns={'name':'varchar'})";
    for input in ["Name\nAlice", "Alice"] {
        assert_eq!(
            csv(input).execute_one(sql).unwrap().rows,
            vec![vec![Text("Alice".into())]]
        );
    }
}

#[test]
fn typed_first_row_is_not_a_header() {
    for text in ["001\n002", "id\n001\n002"] {
        let result = csv(text)
            .execute_one("from read_csv('test', columns={'id':'int'})")
            .unwrap();
        assert_eq!(result.rows, vec![vec![Int(1)], vec![Int(2)]]);
    }
}

#[test]
fn leading_blanks_do_not_replace_the_header() {
    for sql in [
        "from read_csv('test', columns={'id':'int'}, header=true)",
        "from read_csv('test', columns={'id':'int'})",
    ] {
        assert_eq!(
            csv("\n\r\nid\n1\n\n").execute_one(sql).unwrap().rows,
            vec![vec![Int(1)], vec![Null]]
        );
    }
}

#[test]
fn explicit_single_column_preserves_blank_records() {
    let result = csv("\r\n1\n\n")
        .execute_one("from read_csv('test', columns={'id':'int'}, header=false)")
        .unwrap();
    assert_eq!(result.rows, vec![vec![Null], vec![Int(1)], vec![Null]]);
}

#[test]
fn empty_csv_can_use_a_declared_schema() {
    let result = csv("")
        .execute_one("from read_csv('test', columns={'id':'int'}, auto_detect=false)")
        .unwrap();
    assert_eq!(result.names, ["id"]);
    assert!(result.rows.is_empty());
    assert!(csv("").execute_one("from read_csv('test')").is_err());
}

#[test]
fn delimiter_detection_distinguishes_literal_and_opening_quotes() {
    for (input, expected) in [("  \"x|1\ny|2", "  \"x"), (" \"x\"\";z\"|1\ny|2", "x\";z")] {
        let out = csv(input)
            .execute_one("from read_csv('test', header=false)")
            .unwrap();
        assert_eq!(out.rows[0], vec![Text(expected.into()), Int(1)]);
    }
}

#[test]
fn only_one_space_can_precede_an_opening_quote() {
    let out = csv("1, \"x\"\n2,  \"x\"\n")
        .execute_one("from read_csv('test', columns={'i':'int','s':'varchar'}, auto_detect=false)")
        .unwrap();
    assert_eq!(
        out.rows,
        vec![
            vec![Int(1), Text("x".into())],
            vec![Int(2), Text("  \"x\"".into())]
        ]
    );
}

#[test]
fn handles_quotes_newlines_and_inferred_types() {
    let mut db = csv(
        "\u{feff}ID;Price;ok;Note;Note\r\n2;2.5;true;\"a;\"\"b\"\"\r\nc\";\"\"\r\n1;1;false;;x",
    );
    let out = db.execute_one("select f.id, price, ok, note, note_1 from read_csv_auto('test', allow_quoted_nulls=false) as f order by id").unwrap();
    assert_eq!(
        out.rows,
        vec![
            vec![Int(1), Real(1.0), Bool(false), Null, Text("x".into())],
            vec![
                Int(2),
                Real(2.5),
                Bool(true),
                Text("a;\"b\"\r\nc".into()),
                Text(String::new())
            ],
        ]
    );
}

#[test]
fn explicit_schema_and_automatic_names() {
    let mut db = csv("notes\n001|2\n002|NA\n");
    db.execute_one("create table t as from read_csv('test', skip=1, columns={'id':'varchar','n':'int'}, auto_detect=false, sep='|',nullstr='NA')").unwrap();
    assert_eq!(
        db.execute_one("select id,n from t").unwrap().rows,
        vec![
            vec![Text("001".into()), Int(2)],
            vec![Text("002".into()), Null]
        ]
    );
    assert_eq!(db.execute_one("select column0 from read_csv('test', skip=1, header=false, all_varchar=true) where column1='2'").unwrap().rows,
        vec![vec![Text("001".into())]]);
}

#[test]
fn rejects_invalid_input_without_partial_results() {
    for text in ["id\n\"1", "id\n\"1\"x", "id,n\n1\n", "id\n\0"] {
        assert!(csv(text).execute_one("from read_csv('test')").is_err());
    }
    let mut db = csv("1\nx");
    assert!(
        db.execute_one(
            "create table t as select * from read_csv('test', columns={'i':'int'}, header=false)"
        )
        .is_err()
    );
    assert!(db.execute_one("select * from t").is_err());
    for args in [
        "'test', ignore_errors=true",
        "'test', sep=',', delim='|'",
        "'test', auto_detect=false",
        "['test']",
        "'test', columns={'a':'int','A':'int'}",
    ] {
        assert!(db.execute_one(&format!("from read_csv({args})")).is_err());
    }
}

#[test]
fn detected_delimiter_must_match_declared_width() {
    let sql = "from read_csv('test', header=false, columns={'a':'varchar','b':'int','c':'int'})";
    for (input, first) in [
        ("a,b;c|1|2\nd;e|3|4\n", "a,b;c"),
        ("a;b|1|2\nd;e|3|4\n", "a;b"),
    ] {
        assert_eq!(
            csv(input).execute_one(sql).unwrap().rows,
            vec![
                vec![Text(first.into()), Int(1), Int(2)],
                vec![Text("d;e".into()), Int(3), Int(4)],
            ]
        );
    }
}

#[test]
fn consistent_delimiter_takes_priority_over_skipping_a_preamble() {
    let rows = csv("a,b;c\nd;e|x\nf;g|y")
        .execute_one("from read_csv_auto('test', header=false)")
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![
            vec![Text("a,b".into()), Text("c".into())],
            vec![Text("d".into()), Text("e|x".into())],
            vec![Text("f".into()), Text("g|y".into())],
        ]
    );
}

#[test]
fn preamble_detection_requires_consistent_data_and_an_implicit_delimiter() {
    let sql = "from read_csv_auto('test', header=false)";
    for input in ["notes\n1,2\n3,4", "\nnotes\n1,2\n3,4"] {
        assert_eq!(
            csv(input).execute_one(sql).unwrap().rows,
            vec![vec![Int(1), Int(2)], vec![Int(3), Int(4)]]
        );
    }
    assert!(csv("notes\n1,2\n3,4,5").execute_one(sql).is_err());
    assert!(
        csv("notes\n1,2\n3,4")
            .execute_one("from read_csv_auto('test', header=false, delim=',')")
            .is_err()
    );
}

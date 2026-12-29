use pointer::{Session, Value};

#[test]
fn invalid_input_precedes_execution_and_aborts_transactions() {
    let mut db = Session::default();
    let err = db
        .execute_bytes(b"CREATE TABLE t(i INT);\r\n  --\xff")
        .unwrap_err();
    assert_eq!(err, b"Parser Error: Invalid UTF-8 in query (byte sequence mismatch)\n\nLINE 2:   --\xff\n            ^");
    db.execute_one("CREATE TABLE t(i INT)").unwrap();
    db.execute_one("BEGIN").unwrap();
    db.execute_one_bytes(b"SELECT '\xff'").unwrap_err();
    assert_eq!(
        db.execute_one("SELECT 1").unwrap_err(),
        "transaction is aborted"
    );
    db.execute_one("ROLLBACK").unwrap();
    let result = db.execute_one_bytes("SELECT 'é�'".as_bytes()).unwrap();
    assert_eq!(result.rows, vec![vec![Value::Text("é�".into())]]);
    db.execute_one_bytes(b"SELECT 1; SELECT 2").unwrap_err();
}

#[test]
fn json_uses_byte_positions_and_is_connection_local() {
    let mut db = Session::default();
    db.execute_one("SET errors_as_json=true").unwrap();
    for (sql, pos, reason) in [
        (&b"select '\xc3\xa9\xff';"[..], 10, "byte sequence mismatch"),
        (b"select '\xc3(';", 9, "byte sequence mismatch"),
        (b"select '\xed\xa0\x80';", 8, "invalid unicode"),
        (b"select 1; -- \xe2", 13, "byte sequence mismatch"),
    ] {
        let err = db.execute_one_bytes(sql).unwrap_err();
        assert_eq!(
            String::from_utf8(err).unwrap(),
            format!(
                r#"{{"exception_type":"Parser","exception_message":"Invalid UTF-8 in query ({reason})","location":"[{pos},0]","position":"{pos}","error_subtype":"SYNTAX_ERROR"}}"#
            )
        );
    }
    let plain = db.connect().execute_one_bytes(b"\xff").unwrap_err();
    assert!(plain.starts_with(b"Parser Error:"));
    db.execute_one("RESET errors_as_json").unwrap();
    assert_eq!(db.execute_one_bytes(b"\xff").unwrap_err(), plain);
    db.execute_one("SET errors_as_json=bogus").unwrap_err();
}

// Only the statement subset used by invalid_utf8_parser_location.test.
// Do not decode SQL or accept unrelated parser errors as expected failures.
fn replay(input: &[u8]) -> Result<usize, String> {
    let mut db = Session::default();
    let mut lines = input.split(|&b| b == b'\n').peekable();
    let mut count = 0;
    while let Some(header) = lines.next() {
        if header.is_empty() || header.starts_with(b"#") {
            continue;
        }
        let mut body = Vec::new();
        while let Some(line) = lines.next_if(|line| !line.is_empty()) {
            body.push(line);
        }
        count += 1;
        match header {
            b"statement ok" => {
                db.execute_one_bytes(&body.join(&b'\n'))
                    .map_err(|e| format!("record {count}: {e:?}"))?;
            }
            b"statement error" => {
                let [sql @ .., b"----", expected] = body.as_slice() else {
                    return Err(format!("record {count}: missing expectation"));
                };
                let sql = sql.join(&b'\n');
                let err = db
                    .execute_one_bytes(&sql)
                    .err()
                    .ok_or_else(|| format!("record {count}: expected error"))?;
                if std::str::from_utf8(&sql).is_ok()
                    || !err.windows(expected.len()).any(|w| w == *expected)
                {
                    return Err(format!("record {count}: wrong error: {err:?}"));
                }
            }
            _ => return Err(format!("record {count}: unsupported header")),
        }
    }
    Ok(count)
}

#[test]
fn replay_checks_sql_and_expectations() {
    assert_eq!(
        replay(b"statement error\nSELECT \xff\n----\nLINE 1:"),
        Ok(1)
    );
    assert!(replay(b"statement error\nSELECT \xff\n----\nLINE 2:").is_err());
    assert!(replay(b"statement error\nSELECT 1\n----\nLINE 1:").is_err());
    assert!(replay(b"statement ok\nSELECT \xff").is_err());
    assert!(replay(b"statement error\nSELECT \xff").is_err());
}

#[test]
#[ignore = "requires the pinned DuckDB test/sql tree"]
fn upstream_invalid_utf8() {
    let root = std::path::PathBuf::from(std::env::var_os("DUCKDB_SQL").expect("set DUCKDB_SQL"));
    let input = std::fs::read(root.join("parser/invalid_utf8_parser_location.test")).unwrap();
    assert_eq!(replay(&input), Ok(4));
}

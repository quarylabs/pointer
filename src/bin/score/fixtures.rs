use pointer::Session;
use std::{ffi::OsString, io, sync::Arc};

// A read-only fixture provider cannot meet a writer-only extension requirement.
// Look only at SQL, never expected results. Execution still has to complete a scan.
pub(super) fn has_parquet_literal(lines: &[&str]) -> bool {
    use sqlparser::{
        dialect::DuckDbDialect,
        tokenizer::{Token, Tokenizer},
    };
    if !matches!(
        lines[0].split_ascii_whitespace().next(),
        Some("statement" | "query")
    ) {
        return false;
    }
    let end = lines
        .iter()
        .position(|s| *s == "----")
        .unwrap_or(lines.len());
    let sql = lines[1..end].join("\n");
    let Ok(mut tokens) = Tokenizer::new(&DuckDbDialect {}, &sql).tokenize() else {
        return false;
    };
    tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
    tokens.iter().enumerate().any(|(i, t)| {
        let Token::SingleQuotedString(path) = t else {
            return false;
        };
        if relative(path, "parquet-testing/").is_none() || !parquet_extension(path) {
            return false;
        }
        match &tokens[..i] {
            [.., Token::Word(w), Token::LParen] if w.quote_style.is_none() => {
                w.value.eq_ignore_ascii_case("read_parquet")
                    || w.value.eq_ignore_ascii_case("parquet_scan")
            }
            [.., Token::Word(w)] if w.quote_style.is_none() => {
                w.value.eq_ignore_ascii_case("from") || w.value.eq_ignore_ascii_case("join")
            }
            [.., Token::Comma] => true,
            _ => false,
        }
    })
}

fn relative<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    path.strip_prefix("{DATA_DIR}/")
        .or_else(|| path.strip_prefix("data/"))?
        .strip_prefix(prefix)
}

fn parquet_extension(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".parquet")
}

pub(super) fn session(args: &[OsString]) -> io::Result<Session> {
    let mut csv = None;
    let mut parquet = None;
    for pair in args.chunks(2) {
        match pair {
            [flag, dir] if flag == "--fixture-root" && csv.is_none() => {
                let read = reader(dir, "csv/", |s| s.ends_with(".csv"))?;
                csv = Some(Arc::new(move |path: &str| {
                    String::from_utf8(read(path)?)
                        .map_err(|_| "cannot read UTF-8 CSV fixture".into())
                }) as Arc<pointer::CsvReader>);
            }
            [flag, dir] if flag == "--parquet-root" && parquet.is_none() => {
                parquet = Some(reader(dir, "parquet-testing/", parquet_extension)?);
            }
            _ => {
                return Err(io::Error::other(
                    "score TEST_SQL [--fixture-root DATA_CSV] [--parquet-root DATA_PARQUET_TESTING]",
                ));
            }
        }
    }
    Ok(Session::with_fixture_readers(csv, parquet))
}

#[cfg(not(target_os = "linux"))]
fn reader(_: &OsString, _: &str, _: fn(&str) -> bool) -> io::Result<Arc<pointer::ParquetReader>> {
    Err(io::Error::other("fixtures require Linux openat2"))
}

#[cfg(target_os = "linux")]
fn reader(
    dir: &OsString,
    prefix: &'static str,
    valid_extension: fn(&str) -> bool,
) -> io::Result<Arc<pointer::ParquetReader>> {
    use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
    use std::{fs::File, io::Read, os::unix::fs::MetadataExt};

    const LIMIT: u64 = 4 * 1024 * 1024;
    let root = openat2(
        CWD,
        dir,
        OFlags::DIRECTORY | OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?;
    let kind = if prefix == "csv/" { "CSV" } else { "Parquet" };
    Ok(Arc::new(move |path: &str| {
        let name = relative(path, prefix).ok_or_else(|| format!("expected {kind} fixture path"))?;
        if !valid_extension(name)
            || name.split('/').any(|part| {
                part.is_empty()
                    || part.starts_with('.')
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._- ".contains(&b))
            })
        {
            return Err(format!("invalid {kind} fixture path"));
        }
        // Enforce containment during lookup, not with a check followed by a second open.
        let file = File::from(
            openat2(
                &root,
                name,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
            )
            .map_err(|_| format!("cannot open {kind} fixture"))?,
        );
        let meta = file
            .metadata()
            .map_err(|_| format!("cannot stat {kind} fixture"))?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > LIMIT {
            return Err(format!("expected small regular {kind} fixture"));
        }
        let mut bytes = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| format!("cannot read {kind} fixture"))?;
        if bytes.len() as u64 > LIMIT {
            return Err(format!("{kind} fixture too large"));
        }
        Ok(bytes)
    }))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{run, run_with};
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn only_explicit_regular_csv_fixtures_are_readable() {
        let dir = std::env::temp_dir().join(format!("pointer-fixtures-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let root = dir.join("csv");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/a.csv"), "id,name\n1,Sam\n").unwrap();
        fs::write(dir.join("outside.csv"), "id\n2\n").unwrap();
        fs::write(root.join("other.txt"), "id\n2\n").unwrap();
        fs::write(root.join("invalid.csv"), [255]).unwrap();
        fs::File::create(root.join("large.csv"))
            .unwrap()
            .set_len(4 * 1024 * 1024 + 1)
            .unwrap();
        fs::create_dir(root.join("folder.csv")).unwrap();
        symlink(&dir, root.join("link")).unwrap();
        symlink(dir.join("outside.csv"), root.join("direct.csv")).unwrap();
        fs::hard_link(dir.join("outside.csv"), root.join("hard.csv")).unwrap();

        let input =
            "query T reader\nselect name from read_csv('{DATA_DIR}/csv/nested/a.csv')\n----\nSam";
        assert_ne!(run(input).2, "PASS");
        let mut db = session(&["--fixture-root".into(), root.clone().into_os_string()]).unwrap();
        assert_eq!(run_with(input, db.connect()).2, "PASS");
        for path in [
            "data/csv/../outside.csv",
            "data/csv/link/outside.csv",
            "data/csv/direct.csv",
            "data/csv/hard.csv",
            "data/csv/folder.csv",
            "data/csv/invalid.csv",
            "data/csv/large.csv",
            "data/csv/other.txt",
            "data/csv/nested/*.csv",
            "data/csv//outside.csv",
            "https://example.org/data/csv/a.csv",
            "file:///outside.csv",
            "/outside.csv",
            "outside.csv",
        ] {
            assert!(
                db.execute_one(&format!("select * from read_csv('{path}')"))
                    .is_err(),
                "{path}"
            );
        }
        assert!(
            db.execute_one("copy (select 1) to 'data/csv/new.csv'")
                .is_err()
        );
        assert!(!root.join("new.csv").exists());
        assert_eq!(
            fs::read_to_string(root.join("nested/a.csv")).unwrap(),
            "id,name\n1,Sam\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn requirement_does_not_enable_writer_only_setup_or_expected_paths() {
        let db = Session::with_fixture_readers(None, Some(Arc::new(|_| panic!("unexpected read"))));
        for tail in [
            "statement ok\ncopy t to 'data/parquet-testing/out.parquet'",
            "query T\nselect 1\n----\n'data/parquet-testing/fake.parquet'",
        ] {
            let input = format!("require parquet\n\nstatement ok\nselect 1\n\n{tail}");
            assert_eq!(run_with(&input, db.connect()).0, 0);
        }
        assert!(!has_parquet_literal(&[
            "statement ok",
            "select 1 -- 'data/parquet-testing/fake.parquet'"
        ]));
    }

    fn sample(ids: &[i64]) -> Vec<u8> {
        sample_with_label(ids, b"a\0b")
    }

    fn sample_with_label(ids: &[i64], last_label: &[u8]) -> Vec<u8> {
        use parquet::{
            data_type::{ByteArray, ByteArrayType, Int64Type},
            file::writer::SerializedFileWriter,
            schema::parser::parse_message_type,
        };
        let schema = parse_message_type(
            "message sample { REQUIRED INT64 id; OPTIONAL BINARY label (UTF8); REQUIRED BINARY payload; }",
        ).unwrap();
        let mut file =
            SerializedFileWriter::new(Vec::new(), Arc::new(schema), Default::default()).unwrap();
        for (i, &id) in ids.iter().enumerate() {
            let mut group = file.next_row_group().unwrap();
            let mut col = group.next_column().unwrap().unwrap();
            col.typed::<Int64Type>()
                .write_batch(&[id, id + 1], None, None)
                .unwrap();
            col.close().unwrap();
            let mut col = group.next_column().unwrap().unwrap();
            let label = if i + 1 == ids.len() {
                last_label
            } else {
                b"a\0b"
            };
            col.typed::<ByteArrayType>()
                .write_batch(&[ByteArray::from(label)], Some(&[0, 1]), None)
                .unwrap();
            col.close().unwrap();
            let mut col = group.next_column().unwrap().unwrap();
            col.typed::<ByteArrayType>()
                .write_batch(
                    &[ByteArray::from(vec![0, 255]), ByteArray::from("ok")],
                    None,
                    None,
                )
                .unwrap();
            col.close().unwrap();
            group.close().unwrap();
        }
        file.into_inner().unwrap()
    }

    #[test]
    fn parquet_scan_checks_all_groups_and_preserves_nulls_and_blobs() {
        let input = r#"require parquet

query ITT reader
FROM 'data/parquet-testing/x.parquet'
----
1	NULL	\x00\xFF
2	a\0b	ok
3	NULL	\x00\xFF
4	a\0b	ok

query I
select count(label) from parquet_scan('data/parquet-testing/x.parquet') where id > 2
----
1"#;
        assert_ne!(run(input).2, "PASS");
        let db = Session::with_fixture_readers(None, Some(Arc::new(|_| Ok(sample(&[1, 3])))));
        assert_eq!(run_with(input, db.connect()).2, "PASS");
        assert_ne!(
            run_with(&input.replace("4\t", "5\t"), db.connect()).2,
            "PASS"
        );
        assert_ne!(
            run_with("require parquet\n\nstatement ok\nselect 1", db.connect()).2,
            "PASS"
        );
        assert_ne!(
            run_with(
                &format!(
                    "{input}\n\nstatement error\ncopy t to 'x.parquet'\n----\ninteger overflow"
                ),
                db.connect()
            )
            .2,
            "PASS"
        );
        let mut empty = Session::with_fixture_readers(None, Some(Arc::new(|_| Ok(sample(&[])))));
        let out = empty.execute_one("from read_parquet('x.parquet')").unwrap();
        assert_eq!(out.names, ["id", "label", "payload"]);
        assert!(out.rows.is_empty());
    }

    #[test]
    fn parquet_zstd_strings_and_null_columns() {
        use parquet::{
            basic::{Compression, Encoding, LogicalType, Repetition},
            data_type::{ByteArray, ByteArrayType, DataType, Int32Type},
            file::{properties::WriterProperties, writer::SerializedFileWriter},
            schema::types::Type as Schema,
        };

        fn fixture<T: DataType>(
            logical: LogicalType,
            encoding: Encoding,
            values: &[T::T],
            levels: &[i16],
        ) -> Session {
            let field = Schema::primitive_type_builder("v", T::get_physical_type())
                .with_repetition(Repetition::OPTIONAL)
                .with_logical_type(Some(logical))
                .build()
                .unwrap();
            let schema = Schema::group_type_builder("sample")
                .with_fields(vec![Arc::new(field)])
                .build()
                .unwrap();
            let props = WriterProperties::builder()
                .set_dictionary_enabled(false)
                .set_encoding(encoding)
                .set_compression(Compression::ZSTD(Default::default()))
                .build();
            let mut file =
                SerializedFileWriter::new(Vec::new(), Arc::new(schema), Arc::new(props)).unwrap();
            let mut group = file.next_row_group().unwrap();
            let mut col = group.next_column().unwrap().unwrap();
            col.typed::<T>()
                .write_batch(values, Some(levels), None)
                .unwrap();
            col.close().unwrap();
            group.close().unwrap();
            let data = file.into_inner().unwrap();
            Session::with_fixture_readers(None, Some(Arc::new(move |_| Ok(data.clone()))))
        }

        let sql = "from 'data/parquet-testing/x.parquet'";
        for encoding in [
            Encoding::DELTA_LENGTH_BYTE_ARRAY,
            Encoding::DELTA_BYTE_ARRAY,
        ] {
            let db = fixture::<ByteArrayType>(
                LogicalType::String,
                encoding,
                &[
                    ByteArray::from("北京"),
                    ByteArray::from("北京😀"),
                    ByteArray::from(""),
                ],
                &[1, 0, 1, 1],
            );
            let query = format!("query T\n{sql}\n----\n北京\nNULL\n北京😀\n(empty)");
            assert_eq!(run_with(&query, db).2, "PASS");
        }
        let db = fixture::<Int32Type>(LogicalType::Unknown, Encoding::PLAIN, &[], &[0, 0]);
        assert_eq!(
            run_with(&format!("query I\n{sql}\n----\nNULL\nNULL"), db).2,
            "PASS"
        );

        for (db, reason) in [
            (
                fixture::<Int32Type>(LogicalType::Date, Encoding::PLAIN, &[1], &[1]),
                "unsupported Parquet schema",
            ),
            (
                fixture::<Int32Type>(LogicalType::Unknown, Encoding::PLAIN, &[1], &[0, 1]),
                "non-null value in Parquet UNKNOWN column",
            ),
            (
                fixture::<ByteArrayType>(
                    LogicalType::String,
                    Encoding::DELTA_LENGTH_BYTE_ARRAY,
                    &[ByteArray::from("ok"), ByteArray::from(vec![255])],
                    &[1, 1],
                ),
                "invalid Parquet UTF-8",
            ),
        ] {
            let input = format!("statement error\n{sql} limit 1\n----\n{reason}");
            assert_eq!(
                run_with(&input, db.connect()).2,
                format!("record 1: unverified expected error: {reason}")
            );
            assert_eq!(db.parquet_scans(), Some(0));
        }
    }

    #[test]
    fn parquet_load_and_restart_keep_reader_and_completed_scans() {
        let db = Session::with_fixture_readers(None, Some(Arc::new(|_| Ok(sample(&[1])))));
        let mut loaded = db.connect().load_temporary().unwrap();
        loaded
            .execute_one("create table t as from 'x.parquet'")
            .unwrap();
        let mut reopened = loaded.restart().unwrap();
        assert_eq!(reopened.parquet_scans(), Some(1));
        let stored = reopened.execute_one("from t").unwrap();
        let fresh = reopened.execute_one("from 'x.parquet'").unwrap();
        assert_eq!(stored.rows, fresh.rows);
        assert_eq!(db.parquet_scans(), Some(2));
    }

    #[test]
    fn skipped_parquet_ctas_does_not_apply_the_materialization_limit() {
        use parquet::{
            data_type::BoolType, file::writer::SerializedFileWriter,
            schema::parser::parse_message_type,
        };
        let schema = parse_message_type("message sample { REQUIRED BOOLEAN b; }").unwrap();
        let mut file =
            SerializedFileWriter::new(Vec::new(), Arc::new(schema), Default::default()).unwrap();
        let mut group = file.next_row_group().unwrap();
        let mut col = group.next_column().unwrap().unwrap();
        col.typed::<BoolType>()
            .write_batch(&vec![true; 1_000_001], None, None)
            .unwrap();
        col.close().unwrap();
        group.close().unwrap();
        let data = file.into_inner().unwrap();
        let mut db = Session::with_fixture_readers(None, Some(Arc::new(move |_| Ok(data.clone()))));
        db.execute_one("create table t(i int)").unwrap();
        db.execute_one("create table if not exists t as select b from 'large.parquet'")
            .unwrap();
        assert_eq!(
            db.execute_one("from 'large.parquet'").unwrap_err(),
            "Parquet fixture limit"
        );
        assert_eq!(db.parquet_scans(), Some(0));
    }

    #[test]
    fn parquet_signed_int64_preserves_both_bounds_and_small_values() {
        let mut db = Session::with_fixture_readers(
            None,
            Some(Arc::new(|_| Ok(sample(&[i64::MIN, 1, i64::MAX - 1])))),
        );
        db.execute_one("create table bounds as select id from 'x.parquet'")
            .unwrap();
        let schema = db.execute_one("describe bounds").unwrap();
        assert_eq!(schema.rows[0][1], pointer::Value::Text("BIGINT".into()));
        let out = db.execute_one("from bounds").unwrap();
        assert_eq!(
            out.rows,
            [i64::MIN, i64::MIN + 1, 1, 2, i64::MAX - 1, i64::MAX]
                .map(|id| vec![pointer::Value::BigInt(id)])
        );
        assert_eq!(db.parquet_scans(), Some(1));
    }

    #[test]
    fn skipped_parquet_ctas_binds_schema_without_completing_a_scan() {
        let mut db = Session::with_fixture_readers(
            None,
            Some(Arc::new(|_| Ok(sample_with_label(&[1], &[255])))),
        );
        db.execute_one("create table t(i int)").unwrap();
        let skipped = "create table if not exists t as select";
        db.execute_one(&format!("{skipped} id from 'x.parquet'"))
            .unwrap();
        assert!(
            db.execute_one(&format!("{skipped} missing from 'x.parquet'"))
                .is_err()
        );
        assert!(db.execute_one("from 'x.parquet'").is_err());
        assert_eq!(db.parquet_scans(), Some(0));
    }

    #[test]
    fn parquet_setup_never_verifies_an_execution_error() {
        for data in [
            Err("integer overflow".to_string()),
            Ok(b"PAR1badPAR1".to_vec()),
            Ok(sample_with_label(&[1, 3], &[255])),
        ] {
            let db = Session::with_fixture_readers(None, Some(Arc::new(move |_| data.clone())));
            let sql = "select id from read_parquet('x.parquet') limit 1";
            assert_ne!(
                run_with(&format!("statement ok\n{sql}"), db.connect()).2,
                "PASS"
            );
            assert_ne!(
                run_with(
                    &format!("statement error\n{sql}\n----\ninteger overflow"),
                    db.connect()
                )
                .2,
                "PASS"
            );
            assert_eq!(db.parquet_scans(), Some(0));
        }
    }

    #[test]
    fn parquet_requires_its_own_confined_root() {
        let dir = std::env::temp_dir().join(format!("pointer-parquet-{}", std::process::id()));
        let root = dir.join("pq");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&root).unwrap();
        let args = ["--parquet-root".into(), root.clone().into_os_string()];
        let data = sample(&[1]);
        fs::write(root.join("one.PARQUET"), &data).unwrap();
        fs::write(dir.join("outside.parquet"), &data).unwrap();
        fs::hard_link(dir.join("outside.parquet"), root.join("hard.parquet")).unwrap();
        symlink(&dir, root.join("link")).unwrap();
        symlink(dir.join("outside.parquet"), root.join("direct.parquet")).unwrap();
        let input = "require parquet\n\nquery I\nselect count(*) from read_parquet('{DATA_DIR}/parquet-testing/one.PARQUET')\n----\n2";
        let csv = session(&["--fixture-root".into(), args[1].clone()]).unwrap();
        assert_eq!(run_with(input, csv).0, 0);
        assert!(session(&["--parquet-root".into(), root.join("link").into_os_string()]).is_err());
        let mut db = session(&args).unwrap();
        assert_eq!(run_with(input, db.connect()).2, "PASS");
        for path in [
            "data/parquet-testing/../outside.parquet",
            "data/parquet-testing/link/outside.parquet",
            "data/parquet-testing/direct.parquet",
            "data/parquet-testing/hard.parquet",
            "data/parquet-testing/missing.parquet",
            "data/parquet-testing/*.parquet",
            "data/csv/one.PARQUET",
            "https://host/one.PARQUET",
            "file:///one.PARQUET",
            "/one.PARQUET",
        ] {
            assert!(
                db.execute_one(&format!("select * from read_parquet('{path}')"))
                    .is_err(),
                "{path}"
            );
        }
        for sql in [
            "from read_parquet('data/parquet-testing/one.PARQUET', filename=true)",
            "from read_parquet(['data/parquet-testing/one.PARQUET'])",
            "copy (select 1) to 'data/parquet-testing/one.PARQUET'",
        ] {
            assert!(db.execute_one(sql).is_err(), "{sql}");
        }
        assert_eq!(fs::read(root.join("one.PARQUET")).unwrap(), data);
        fs::remove_dir_all(dir).unwrap();
    }
}

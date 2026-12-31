use bytes::Bytes;
use parquet::{
    basic::{Compression, Type},
    file::{
        reader::{FileReader, SerializedFileReader},
        statistics::Statistics,
    },
    record::Field,
};
use pointer::{Session, Value};
use std::io::{self, Write};

fn export(db: &mut Session, sql: &str) -> SerializedFileReader<Bytes> {
    let mut bytes = Vec::new();
    db.export_parquet(sql, &mut bytes).unwrap();
    SerializedFileReader::new(bytes.into()).unwrap()
}

#[test]
fn copy_binds_one_exact_name_and_returns_the_written_count() {
    let mut db = Session::default();
    for (sql, target, count) in [
        (
            "COPY (SELECT * FROM VALUES (42), (NULL) tbl(i)) TO '{TEST_DIR}/stats.parquet' (FORMAT PARQUET);",
            "{TEST_DIR}/stats.parquet",
            2,
        ),
        (
            "copy (select 42 a) to 'lists.my_file_extension' (format parquet)",
            "lists.my_file_extension",
            1,
        ),
        (
            "COPY (SELECT NULL::INT i LIMIT 0) TO 'a''b.PARQUET'",
            "a'b.PARQUET",
            0,
        ),
    ] {
        let mut bytes = Vec::new();
        let output = db.copy_to_parquet(sql, target, &mut bytes).unwrap();
        assert_eq!(output.names, ["Count"]);
        assert_eq!(output.rows, [vec![Value::BigInt(count)]]);
        let file = SerializedFileReader::new(Bytes::from(bytes)).unwrap();
        assert_eq!(file.metadata().file_metadata().num_rows(), count);
        assert!(db.execute_one(sql).is_err());
    }
}

#[test]
fn copy_preserves_query_text_across_comments_and_quoted_delimiters() {
    let mut db = Session::default();
    let mut bytes = Vec::new();
    let sql = "/* π */ COPY (SELECT abs(-42) AS \"λ);\" -- ) TO 'other'\n) TO 'x.parquet'";
    db.copy_to_parquet(sql, "x.parquet", &mut bytes).unwrap();
    let file = SerializedFileReader::new(Bytes::from(bytes)).unwrap();
    let row = file.get_row_iter(None).unwrap().next().unwrap().unwrap();
    assert_eq!(row.into_columns(), [("λ);".to_owned(), Field::Int(42))]);
}

#[test]
fn copy_uses_session_bindings_without_opening_the_destination() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.parquet");
    let name = path.to_str().unwrap();
    let mut db = Session::default();
    db.execute("create table t(i int); begin; insert into t values (40); set variable v = 2")
        .unwrap();
    let sql = format!("copy (select i + getvariable('v') as Answer from t) to '{name}'");
    let mut bytes = Vec::new();
    db.copy_to_parquet(&sql, name, &mut bytes).unwrap();
    assert!(!path.exists());
    let original = bytes.clone();
    assert!(db.copy_to_parquet(&sql, name, &mut bytes).is_err());
    assert_eq!(bytes, original);
    let file = SerializedFileReader::new(Bytes::from(bytes)).unwrap();
    let row = file.get_row_iter(None).unwrap().next().unwrap().unwrap();
    assert_eq!(row.into_columns(), [("Answer".to_owned(), Field::Int(42))]);
}

#[test]
fn copy_rejects_unbound_names_options_and_non_queries_atomically() {
    let mut db = Session::default();
    for sql in [
        "copy (select 1) to 'X.parquet'",
        "copy (select 1; select 2) to 'x.parquet'",
        "copy (select 1;) to 'x.parquet'",
        "copy (select 1) to '../x.parquet'",
        "copy (select 1) to 'https://example.invalid/x.parquet'",
        "copy (select 1) to $target",
        "copy (select 1) from 'x.parquet'",
        "copy (select 1) to 'x.parquet' (format csv)",
        "copy (select 1) to 'x.parquet' (format parquet, format parquet)",
        "copy (select 1) to 'x.parquet' (format parquet, unsupported 1)",
        "copy (select 1) to 'x.parquet' (format parquet, compression gzip)",
        "copy (select 1) to 'x.parquet'; create table t(i int)",
        "copy (create table t(i int)) to 'x.parquet'",
        "copy (select null i) to 'x.parquet'",
        "copy (select 1, 2) to 'x.parquet'",
        "copy (select i from missing) to 'x.parquet'",
    ] {
        let mut bytes = Vec::new();
        assert!(
            db.copy_to_parquet(sql, "x.parquet", &mut bytes).is_err(),
            "{sql}"
        );
        assert!(bytes.is_empty());
    }
    assert!(db.execute_one("select * from t").is_err());
    assert!(
        db.copy_to_parquet("copy (select 1) to 'x.csv'", "x.csv", &mut vec![])
            .is_err()
    );
}

#[test]
fn nullable_integer_preserves_alias_order_and_statistics() {
    let mut db = Session::default();
    db.execute("create table t(i int); begin; insert into t values (42), (null), (-7), (42)")
        .unwrap();
    let file = export(&mut db, r#"select i as "My Column" from t"#);
    let column = file.metadata().row_group(0).column(0);
    assert_eq!(column.column_descr().name(), "My Column");
    assert_eq!(column.column_type(), Type::INT32);
    assert_eq!(column.column_descr().max_def_level(), 1);
    assert_eq!(column.compression(), Compression::SNAPPY);
    let Statistics::Int32(stats) = column.statistics().unwrap() else {
        panic!()
    };
    assert_eq!(stats.min_opt(), Some(&-7));
    assert_eq!(stats.max_opt(), Some(&42));
    assert_eq!(stats.null_count_opt(), Some(1));
    let rows: Vec<_> = file
        .get_row_iter(None)
        .unwrap()
        .map(|row| row.unwrap().into_columns().remove(0).1)
        .collect();
    assert_eq!(
        rows,
        [Field::Int(42), Field::Null, Field::Int(-7), Field::Int(42)]
    );
}

#[test]
fn bound_type_survives_empty_and_all_null_results() {
    let mut db = Session::default();
    for count in [0, 2] {
        let file = export(
            &mut db,
            &format!("select null::integer as i from range({count})"),
        );
        let metadata = file.metadata().file_metadata();
        assert_eq!(metadata.num_rows(), count);
        let column = metadata.schema_descr().column(0);
        assert_eq!(column.name(), "i");
        assert_eq!(column.physical_type(), Type::INT32);
        assert_eq!(column.max_def_level(), 1);
        if count == 0 {
            assert_eq!(file.num_row_groups(), 0);
        } else {
            let stats = file.metadata().row_group(0).column(0).statistics().unwrap();
            assert_eq!(stats.null_count_opt(), Some(2));
            assert!(stats.min_bytes_opt().is_none());
            assert!(stats.max_bytes_opt().is_none());
        }
    }
}

#[test]
fn rejects_other_schemas_and_non_queries_before_writing() {
    let mut db = Session::default();
    for sql in [
        "select null i",
        "select null::bigint i",
        "select 'x' limit 0",
        "select 1, 2",
        "select 1; select 2",
        "create table t(i int)",
        "copy (select 1) to 'ignored.parquet'",
    ] {
        let mut bytes = Vec::new();
        assert!(db.export_parquet(sql, &mut bytes).is_err(), "{sql}");
        assert!(bytes.is_empty());
    }
    assert!(db.execute_one("select * from t").is_err());
}

#[test]
fn rejecting_non_queries_does_not_abort_pending_writes() {
    let mut db = Session::default();
    db.execute("create table t(i int); begin; insert into t values (42)")
        .unwrap();
    for sql in [
        "set variable x = 1",
        "checkpoint",
        "delete from t",
        "prepare p as select 1",
    ] {
        assert!(db.export_parquet(sql, Vec::new()).is_err());
        let copy = format!("copy ({sql}) to 'x.parquet'");
        let mut bytes = Vec::new();
        assert!(db.copy_to_parquet(&copy, "x.parquet", &mut bytes).is_err());
        assert!(bytes.is_empty());
    }
    for sql in [
        "copy (select i from t) to 'x.parquet' (format csv)",
        "copy (select i from t) to 'x.parquet' (format parquet, compression gzip)",
        "copy (select i from t) to 'other.parquet'",
    ] {
        let mut bytes = Vec::new();
        assert!(db.copy_to_parquet(sql, "x.parquet", &mut bytes).is_err());
        assert!(bytes.is_empty());
    }
    db.execute_one("commit").unwrap();
    assert_eq!(
        db.execute_one("from t").unwrap().rows,
        [vec![pointer::Value::Int(42)]]
    );
}

#[test]
fn copy_query_failure_aborts_pending_writes_and_blocks_further_exports() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    for query in [
        "select i from missing",
        "select 1 +",
        "select 'unterminated",
    ] {
        db.execute("begin; insert into t values (42)").unwrap();
        let mut bytes = Vec::new();
        let sql = format!("copy ({query}) to 'x.parquet'");
        assert!(db.copy_to_parquet(&sql, "x.parquet", &mut bytes).is_err());
        assert!(
            db.copy_to_parquet(
                "copy (select i from t) to 'x.parquet'",
                "x.parquet",
                &mut bytes
            )
            .is_err()
        );
        assert!(bytes.is_empty());
        db.execute_one("commit").unwrap();
        assert!(db.execute_one("from t").unwrap().rows.is_empty());
    }
}

#[test]
fn export_binds_division_and_variables_with_session_settings() {
    let mut db = Session::default();
    db.execute_one("set variable n = 7").unwrap();
    let sql = "select getvariable('n') / 2 as i";
    assert!(db.export_parquet(sql, Vec::new()).is_err());
    let copy = format!("copy ({sql}) to 'division.parquet'");
    let mut bytes = Vec::new();
    assert!(
        db.copy_to_parquet(&copy, "division.parquet", &mut bytes)
            .is_err()
    );
    assert!(bytes.is_empty());
    db.execute_one("set integer_division = true").unwrap();
    let file = export(&mut db, sql);
    let row = file.get_row_iter(None).unwrap().next().unwrap().unwrap();
    assert_eq!(row.into_columns(), [("i".into(), Field::Int(3))]);
    db.copy_to_parquet(&copy, "division.parquet", &mut bytes)
        .unwrap();
    let file = SerializedFileReader::new(Bytes::from(bytes)).unwrap();
    let row = file.get_row_iter(None).unwrap().next().unwrap().unwrap();
    assert_eq!(row.into_columns(), [("i".into(), Field::Int(3))]);
}

#[test]
fn reports_sink_failure_on_close() {
    struct Sink;
    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("flush failed"))
        }
    }
    let err = Session::default()
        .export_parquet("select 1 i", Sink)
        .unwrap_err();
    assert!(err.contains("flush failed"), "{err}");
}

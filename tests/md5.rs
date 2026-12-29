use pointer::{Session, Value::*};

#[test]
fn md5_formats_use_utf8_and_raw_bytes_in_duckdb_order() {
    let mut db = Session::default();
    db.execute(r"create table t(b blob); insert into t values ('\x00\x80\xff'), (''), (null)")
        .unwrap();
    let formats = "select md5(b), md5_number(b), md5_number_upper(b), md5_number_lower(b)";
    assert_eq!(
        db.execute_one(&format!("{formats} from t order by b nulls last"))
            .unwrap()
            .rows,
        [
            vec![
                Text("d41d8cd98f00b204e9800998ecf8427e".into()),
                UHugeInt(167830467844043968176572005485231480276),
                UBigInt(338333539836370388),
                UBigInt(9098107892288553193)
            ],
            vec![
                Text("edaa0390b22ab88b20932fa7a5e019ff".into()),
                UHugeInt(339087502730756462050897880056955382509),
                UBigInt(10067843913395448557),
                UBigInt(18381970356168528672)
            ],
            vec![Null; 4]
        ]
    );
    assert_eq!(
        db.execute_one(&format!("{formats} from (select 'é' b) s"))
            .unwrap()
            .rows,
        [vec![
            Text("66ddcd97cfdeabb2f6fb8a999b4bc76f".into()),
            UHugeInt(148579108115578784307187761201246231910),
            UBigInt(12874628942955142502),
            UBigInt(8054489590243458038)
        ]]
    );
}

#[test]
fn md5_binds_input_and_result_types_without_rows() {
    let mut db = Session::default();
    db.execute_one("create table t(i integer)").unwrap();
    for (name, ty) in [
        ("md5", "VARCHAR"),
        ("md5_number", "UHUGEINT"),
        ("md5_number_upper", "UBIGINT"),
        ("md5_number_lower", "UBIGINT"),
    ] {
        assert_eq!(
            db.execute_one(&format!("select typeof({name}(null)), {name}(null)"))
                .unwrap()
                .rows,
            [vec![Text(ty.into()), Null]]
        );
        for args in ["i", "", "'x','y'"] {
            assert!(
                db.execute_one(&format!("select {name}({args}) from t"))
                    .is_err()
            );
        }
    }
}

#[test]
fn md5_projects_filtered_strings_and_constants() {
    let mut db = Session::default();
    db.execute_one("create table strings as select s::varchar s from generate_series(0,10,1) t(s)")
        .unwrap();
    assert_eq!(
        db.execute_one(
            "select MD5(s), md5('1') from strings where s::integer between 1 and 2 order by s"
        )
        .unwrap()
        .rows,
        [
            vec![Text("c4ca4238a0b923820dcc509a6f75849b".into()); 2],
            vec![
                Text("c81e728d9d4c2f636f067f89cc14862c".into()),
                Text("c4ca4238a0b923820dcc509a6f75849b".into())
            ],
        ]
    );
}

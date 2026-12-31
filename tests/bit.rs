use pointer::{Session, Value::*};

#[test]
fn numeric_bits_reinterpret_at_the_destination_width() {
    let mut db = Session::default();
    let row = db
        .execute_one(
            "select (-1)::bit::varchar, (-1)::bit::int, '11111111'::bit::int,
                (-1)::bit::bigint, (-2)::bigint::bit::bigint, (-2)::hugeint::bit::hugeint,
                true::bit::varchar, '10'::bit::bool, 'x3f800000'::bit::float,
                1::double::bit::double, null::bit::int",
        )
        .unwrap();
    assert_eq!(
        row.rows,
        [vec![
            Text("1".repeat(32)),
            Int(-1),
            Int(255),
            BigInt(4294967295),
            BigInt(-2),
            HugeInt(-2),
            Text("00000001".into()),
            Bool(true),
            Float(1.0),
            Real(1.0),
            Null
        ]]
    );
    let row = db
        .execute_one(
            "select (-1)::tinyint::bit::varchar, (-2)::smallint::bit::varchar,
        '11111111'::bit::tinyint, '11111111'::bit::smallint, 'x8000'::bit::smallint",
        )
        .unwrap();
    assert_eq!(
        row.rows,
        [vec![
            Text("11111111".into()),
            Text("1111111111111110".into()),
            TinyInt(-1),
            SmallInt(255),
            SmallInt(-32768)
        ]]
    );
    for (ty, width) in [
        ("bool", 8),
        ("tinyint", 8),
        ("smallint", 16),
        ("int", 32),
        ("bigint", 64),
        ("hugeint", 128),
        ("float", 32),
        ("double", 64),
    ] {
        let sql = format!("select '{}'::bit::{ty}", "0".repeat(width + 1));
        assert!(db.execute_one(&sql).unwrap_err().contains("doesn't fit"));
    }
}

#[test]
fn text_input_is_validated_before_append() {
    let mut db = Session::default();
    db.execute_one("create table bits (b bitstring)").unwrap();
    for invalid in ["x", "X1", "0x01", "2", "01 ", "x0g", "０"] {
        let sql = format!("insert into bits values ('1'), ('{invalid}')");
        assert!(db.execute_one(&sql).is_err());
    }
    db.execute_one("insert into bits values (''), ('x04f'), ('001')")
        .unwrap();
    let rows = db.execute_one("select b::varchar from bits").unwrap().rows;
    assert_eq!(
        rows,
        ["0", "000001001111", "001"].map(|s| vec![Text(s.into())])
    );
}

#[test]
fn bit_comparisons_cast_text_on_either_side() {
    let mut db = Session::default();
    db.execute("create table bits (b bit); insert into bits values ('0001')")
        .unwrap();
    let row = db
        .execute_one("select b = '0001', 'x1' = b, b < '01', '1' = b, b = null from bits")
        .unwrap();
    assert_eq!(
        row.rows,
        [vec![Bool(true), Bool(true), Bool(true), Bool(false), Null]]
    );
    let row = db
        .execute_one("select nullif(b, 'x1'), nullif('1', b) from bits")
        .unwrap();
    assert_eq!(row.rows, [vec![Null, Text("1".into())]]);
    assert!(db.execute_one("select b = '2' from bits").is_err());
}

#[test]
fn grouping_uses_all_digits_in_lexicographic_order() {
    let mut db = Session::default();
    db.execute(
        "create table bits (b bit);
        insert into bits values ('1'), ('01'), ('1'), ('0'), ('00'), (null)",
    )
    .unwrap();
    let rows = db
        .execute_one("select b, count(*) from bits group by b order by b")
        .unwrap()
        .rows;
    for (row, (digits, count)) in rows.iter().zip([("0", 1), ("00", 1), ("01", 1), ("1", 2)]) {
        assert!(matches!(row[0], Bit(_)));
        assert_eq!(row[0].to_string(), digits);
        assert_eq!(row[1], BigInt(count));
    }
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4], [Null, BigInt(1)]);
}

#[test]
fn repeated_restarts_preserve_bit_schema_defaults_and_long_values() {
    let mut db = Session::default().load_temporary().unwrap();
    let long = format!("{}1", "0".repeat(256));
    db.execute(&format!(
        "create table bits (b bit default '001'::bit, i int, t varchar);
        insert into bits values ('{long}', 1, '001'), (null, 2, null)"
    ))
    .unwrap();
    for _ in 0..2 {
        db = db.restart().unwrap();
        let schema = db.execute_one("describe bits").unwrap();
        assert_eq!(schema.rows[0][1], Text("BIT".into()));
        let rows = db
            .execute_one("select * from bits order by i")
            .unwrap()
            .rows;
        assert_eq!(
            rows,
            [
                vec![
                    Bit(long.clone().try_into().unwrap()),
                    Int(1),
                    Text("001".into())
                ],
                vec![Null, Int(2), Null]
            ]
        );
    }
    db.execute_one("insert into bits(i) values (3)").unwrap();
    assert_eq!(
        db.execute_one("select b from bits where i=3").unwrap().rows,
        [vec![Bit(String::from("001").try_into().unwrap())]]
    );
}

#[test]
fn mixed_sort_keys_are_rejected_before_sorting() {
    let mut db = Session::default();
    for sql in [
        "values ('001'), ('100'::bit), ('bad') order by 1",
        "select '001' union all select '100'::bit union all select 'bad' order by 1",
    ] {
        assert!(db.execute_one(sql).is_err());
    }
}

#[test]
fn get_bit_reads_from_the_left_and_propagates_nulls() {
    let mut db = Session::default();
    db.execute(
        "create table bits (b bit, i integer);
         insert into bits values ('101001111', 8), ('00111', 0),
             ('100101010110000000000001', 4), ('111111010100', 4),
             (null, -1), ('1', null)",
    )
    .unwrap();
    let out = db.execute_one("select get_bit(b, i) from bits").unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1)],
            vec![Int(0)],
            vec![Int(0)],
            vec![Int(1)],
            vec![Null],
            vec![Null]
        ]
    );
    let out = db
        .execute_one(
            "select get_bit('101010101010101010'::bit, 6), get_bit('110'::bit, 2),
                get_bit('1010000'::bit, 0), get_bit('0', '0'), get_bit(null, null)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1), Int(0), Int(1), Int(0), Null]]);
    let out = db
        .execute_one("select get_bit('bad', null::int), get_bit(null::bit, 'bad')")
        .unwrap();
    assert_eq!(out.rows, [vec![Null, Null]]);
}

#[test]
fn get_bit_checks_bounds_and_argument_types() {
    let mut db = Session::default();
    for index in [-1, 3, 6, i32::MAX] {
        let sql = format!("select get_bit('001'::bit, {index})");
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            format!("Out of Range Error: bit index {index} out of valid range (0..2)")
        );
    }
    for args in [
        "'1'::varchar, 0",
        "1, 0",
        "'1'::bit, 0::bigint",
        "'1', true",
    ] {
        let sql = format!("select get_bit({args})");
        assert!(db.execute_one(&sql).unwrap_err().contains("Binder Error"));
    }
}

#[test]
fn set_bit_returns_new_bit_digits_without_mutating_input() {
    let mut db = Session::default();
    db.execute(
        "create table t (b bit, i int, d int);
        insert into t values ('001', 0, 1), ('111', 2, 0), ('0', 0, 0);",
    )
    .unwrap();
    let out = db
        .execute_one("select set_bit(b,i,d), b, get_bit(set_bit(b,i,d),i) from t")
        .unwrap();
    for (row, (updated, original, digit)) in
        out.rows
            .iter()
            .zip([("101", "001", 1), ("110", "111", 0), ("0", "0", 0)])
    {
        assert!(matches!(&row[0], Bit(x) if x.to_string() == updated));
        assert_eq!(row[1].to_string(), original);
        assert_eq!(row[2], Int(digit));
    }
    assert_eq!(out.rows.len(), 3);
    let out = db.execute_one("select set_bit('bad',null,1),set_bit(null::bit,-1,7),set_bit('0',-1,null),set_bit('001','1','1')::varchar").unwrap();
    assert_eq!(out.rows, [vec![Null, Null, Null, Text("011".into())]]);
}

#[test]
fn set_bit_validates_digit_before_index() {
    let mut db = Session::default();
    for index in [-1, 3, i32::MAX] {
        let sql = format!("select set_bit('001'::bit, {index}, 1)");
        assert_eq!(
            db.execute_one(&sql).unwrap_err(),
            format!("Out of Range Error: bit index {index} out of valid range (0..2)")
        );
    }
    for args in ["'11111'::bit, 2, 7", "'0', 6, -1"] {
        assert_eq!(
            db.execute_one(&format!("select set_bit({args})"))
                .unwrap_err(),
            "Invalid Input Error: The new bit must be 1 or 0"
        );
    }
    for args in ["'1'::varchar,0,1", "1,0,1", "'1',0::bigint,1", "'1',0,true"] {
        assert!(
            db.execute_one(&format!("select set_bit({args})"))
                .unwrap_err()
                .contains("Binder Error")
        );
    }
}

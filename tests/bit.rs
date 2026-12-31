use pointer::{Session, Value::*};

#[test]
fn octet_length_counts_partial_bytes_and_requires_bit() {
    let mut db = Session::default();
    db.execute(
        "create table bit_sizes (b bit);
                insert into bit_sizes values ('0'), ('00000000'), ('000000001'), ('xFFFF'), (null)",
    )
    .unwrap();
    let out = db
        .execute_one("select octet_length(b) from bit_sizes")
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![BigInt(1)],
            vec![BigInt(1)],
            vec![BigInt(2)],
            vec![BigInt(2)],
            vec![Null]
        ]
    );
    let out = db
        .execute_one("select octet_length(bitstring('1', 203)), octet_length(null::bit)")
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(26), Null]]);
    for input in ["null", "'1'", "'1'::varchar", "1"] {
        assert!(
            db.execute_one(&format!("select octet_length({input})"))
                .is_err()
        );
    }
}

#[test]
fn bitstring_pads_binary_digits_and_preserves_bit_type() {
    let mut db = Session::default();
    db.execute(
        "create table inputs (v varchar, n integer);
                insert into inputs values ('01', 4), ('1', 1), (null, 3), ('bad', null);
                create table padded as select bitstring(v,n) as b from inputs",
    )
    .unwrap();
    let out = db
        .execute_one("select b::varchar, bit_length(b) from padded")
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Text("0001".into()), BigInt(4)],
            vec![Text("1".into()), BigInt(1)],
            vec![Null, Null],
            vec![Null, Null],
        ]
    );
    let out = db
        .execute_one(
            "select bitstring('x1'::bit,4)::varchar, bitstring('x1'::bit,5)::varchar,
        bit_length(bitstring('0101011',203)), bit_length('é'), bit_length(''), bit_length(null),
        bitstring('1','4')::varchar, bitstring(null,4)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Text("0001".into()),
            Text("00001".into()),
            BigInt(203),
            BigInt(16),
            BigInt(0),
            Null,
            Text("0001".into()),
            Null
        ]]
    );
}

#[test]
fn bit_functions_reject_invalid_inputs_without_truncating() {
    let mut db = Session::default();
    for (expr, error) in [
        (
            "bitstring('x1'::bit,3)",
            "Invalid Input Error: Length must be equal or larger",
        ),
        (
            "bitstring('001',2)",
            "Invalid Input Error: Length must be equal or larger",
        ),
        (
            "bitstring('1',-1)",
            "Invalid Input Error: The bitstring length cannot be negative",
        ),
        (
            "bitstring('',0)",
            "Conversion Error: Cannot cast empty string",
        ),
        ("bitstring('x1',5)", "Conversion Error: Invalid character"),
        ("bitstring('1')", "Binder Error"),
        ("bitstring(1,3)", "Binder Error"),
        ("bitstring('1',4::bigint)", "Binder Error"),
        ("bit_length(1)", "Binder Error"),
    ] {
        let err = db.execute_one(&format!("select {expr}")).unwrap_err();
        assert!(err.contains(error), "{expr}: {err}");
    }
}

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

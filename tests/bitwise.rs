use pointer::{Session, Value::*};

#[test]
fn scalar_complement_preserves_coalesce_width() {
    let sql = "select coalesce(1,(select 2147483647+1),(select ~1))";
    assert_eq!(
        Session::default().execute_one(sql).unwrap().rows,
        [vec![Int(1)]]
    );
}

#[test]
fn shift_width_is_known_before_scalar_branch_pruning() {
    for test in [
        "~((-1)::tinyint >> 8) = -1",
        "~((-1)::tinyint >> 8::integer) = 0",
        "~(-1 >> 8::tinyint) = -1",
        "~(((-1)::tinyint | 0) >> 8) = -1",
        "~(((-1)::tinyint + 0) >> 8) = -1",
        "-((-127)::tinyint - 1) = 128",
        "-(~127::tinyint) >> 7 = 1",
    ] {
        let sql = format!("select if({test}, (select 42), (select 2147483647+1))");
        assert_eq!(
            Session::default().execute_one(&sql).unwrap().rows,
            [vec![Int(42)]],
            "{test}"
        );
    }
}

#[test]
fn constant_complement_skips_unused_scalar_branch() {
    let sql = "select if(~0 = -1, 1, (select 2147483647+1))";
    assert_eq!(
        Session::default().execute_one(sql).unwrap().rows,
        [vec![Int(1)]]
    );
}

#[test]
fn null_bitwise_fallback_widens_coalesce() {
    for fallback in ["null & null", "(select null & null)", "(select ~null)"] {
        let sql = format!("select coalesce(1,(select 2147483647+1),{fallback})");
        assert_eq!(
            Session::default().execute_one(&sql).unwrap_err(),
            "integer overflow"
        );
    }
}

#[test]
fn untyped_nulls_bind_to_bigint() {
    let mut db = Session::default();
    db.execute_one(
        "create table bits as select null << null a, null >> null b,
                    null & null c, null | null d, xor(null,null) e, ~null f",
    )
    .unwrap();
    db.execute_one(
        "insert into bits values (2147483648,2147483648,2147483648,
                    2147483648,2147483648,2147483648)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from bits").unwrap().rows,
        [vec![Null; 6], vec![BigInt(2147483648); 6]]
    );
}

#[test]
fn signed_columns_and_nulls() {
    let mut db = Session::default();
    db.execute(
        "create table bits(i tinyint, j tinyint);
                insert into bits values (1, 2), (null, -1), (-1, null);",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select i << j, i >> j, i & j, i | j, xor(i,j) from bits")
            .unwrap()
            .rows,
        [
            vec![TinyInt(4), TinyInt(0), TinyInt(0), TinyInt(3), TinyInt(3)],
            vec![Null; 5],
            vec![Null; 5]
        ]
    );
    assert_eq!(
        db.execute_one(
            "select (-3)::tinyint >> 1, (-3)::tinyint & 3,
                         (-3)::tinyint | 1::integer, xor((-3)::tinyint, 2::smallint),
                         1::tinyint | 128, 1 << 2::bigint"
        )
        .unwrap()
        .rows,
        [vec![
            TinyInt(-2),
            TinyInt(1),
            Int(-3),
            SmallInt(-1),
            Int(129),
            BigInt(4)
        ]]
    );
}

#[test]
fn shifts_check_the_common_signed_width() {
    let mut db = Session::default();
    for (ty, bits) in [
        ("tinyint", 8),
        ("smallint", 16),
        ("integer", 32),
        ("bigint", 64),
        ("hugeint", 128),
    ] {
        let last = bits - 1;
        let sql = format!(
            "select 1::{ty} << {}, (-1)::{ty} >> {last},
                           (-1)::{ty} >> {bits}, 1::{ty} >> -1, 0::{ty} << {bits}",
            bits - 2
        );
        assert_eq!(
            db.execute_one(&sql).unwrap().rows[0]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                (1_i128 << (bits - 2)).to_string(),
                "-1".into(),
                "0".into(),
                "0".into(),
                "0".into()
            ]
        );
        for expr in [
            format!("1::{ty} << {last}"),
            format!("1::{ty} << {bits}"),
            format!("4::{ty} << {}", bits - 2),
            format!("(-1)::{ty} << 0"),
            format!("0::{ty} << -1"),
        ] {
            assert!(db.execute_one(&format!("select {expr}")).is_err(), "{expr}");
        }
    }
}

#[test]
fn complement_binds_below_arithmetic_and_above_bitwise() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select ~1 + 2, ~1 * 2, ~(1 + 2), (~1) + 2,
                               ~1 & 3, ~1 | 3, 5 & ~1 + 2, ~ ~1 + 2,
                               ~127::tinyint, ~null::smallint, ~0::hugeint"
        )
        .unwrap()
        .rows,
        [vec![
            Int(-4),
            Int(-3),
            Int(-4),
            Int(0),
            Int(2),
            Int(-1),
            Int(4),
            Int(3),
            TinyInt(-128),
            Null,
            HugeInt(-1)
        ]]
    );
    assert!(db.execute_one("select ~1::double from range(0)").is_err());
}

#[test]
fn bitwise_precedence_and_binding() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select 1 | 2 & 4, 1 | 2 << 2, 1 << 1 + 2,
                         1 between 0 and 2 & 1, 1 & 3 = 1"
        )
        .unwrap()
        .rows,
        [vec![Int(0), Int(12), Int(8), Bool(false), Bool(true)]]
    );
    for expr in ["1.0 << 1", "xor(1, true)", "1 & 'oops'", "1 # 2", "xor(1)"] {
        assert!(
            db.execute_one(&format!("select {expr} from range(0)"))
                .is_err(),
            "{expr}"
        );
    }
}

#[test]
fn regex_capture_index_uses_bound_shift_width() {
    let sql = "select regexp_extract('ab','(a)(b)',((-1)::tinyint >> 8)+1)";
    assert_eq!(
        Session::default().execute_one(sql).unwrap().rows,
        [vec![Text("a".into())]]
    );
}

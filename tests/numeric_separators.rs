use pointer::{Session, Value::*};

#[test]
fn separators_apply_before_numeric_binding() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select 100_050, -2_147_483_648, 9_007_199_254_740_993,
                    9_223_372_036_854_775_808, 1_2.1_2E1_0, .1_2, 1_2.,
                    -1_2e-0_1, 1e+0_2, 1_2.3_4e-0_1"
        )
        .unwrap()
        .rows,
        [vec![
            Int(100050),
            Int(i32::MIN),
            BigInt(9007199254740993),
            HugeInt(9223372036854775808),
            Real(121200000000.0),
            Real(0.12),
            Real(12.0),
            Real(-1.2),
            Real(100.0),
            Real(1.234),
        ]]
    );
    assert_eq!(
        db.execute_one("select count(*) from range(100_000)")
            .unwrap()
            .rows,
        [vec![BigInt(100000)]]
    );
}

#[test]
fn aliases_and_quoted_text_are_not_separators() {
    let mut db = Session::default();
    for (expr, name, value) in [
        ("1__2", "__2", Int(1)),
        ("1_", "_", Int(1)),
        ("1._2", "_2", Real(1.0)),
        ("1e_2", "e_2", Int(1)),
        ("1 _2", "_2", Int(1)),
        ("1/*1_2*/_2", "_2", Int(1)),
        ("1_2_foo", "_foo", Int(12)),
        ("1_2L", "l", Int(12)),
        ("1_2e3 e4", "e4", Real(12000.0)),
        ("1_2e3e_4", "e_4", Real(12000.0)),
        ("1_2 as _3", "_3", Int(12)),
        ("1_2 \"3_4\"", "3_4", Int(12)),
    ] {
        let output = db.execute_one(&format!("select {expr}")).unwrap();
        assert_eq!(output.names, [name], "{expr}");
        assert_eq!(output.rows, [vec![value]], "{expr}");
    }
    assert_eq!(
        db.execute_one(
            "select 'é1_2', -- 3_4
                    t._1_2, 'π', 5_6 from (select 7_8 as _1_2) t"
        )
        .unwrap()
        .rows,
        [vec![
            Text("é1_2".into()),
            Int(78),
            Text("π".into()),
            Int(56)
        ]]
    );
}

#[test]
fn malformed_numbers_do_not_become_valid_arithmetic() {
    for expr in ["1_2e+3e4", "1_2e3E-4", "1e0_2e4"] {
        assert!(
            Session::default()
                .execute_one(&format!("select {expr}"))
                .is_err(),
            "{expr}"
        );
    }
    for expr in ["1__2", "1_", "1._2", "1_.2", "1e_2", "1_2.3_4.", "1_2e+_3"] {
        assert!(
            Session::default()
                .execute_one(&format!("select ({expr})"))
                .is_err(),
            "{expr}"
        );
    }
}

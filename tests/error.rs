use pointer::{Session, Value::*};

#[test]
fn error_is_null_typed_and_only_evaluates_selected_messages() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select case i when 0 then i else error('unused') end,
                if(false, error('bad'::int::varchar), 'ok'),
                coalesce(7, error('unused')), error(NULL)
         from range(1) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![BigInt(0), Text("ok".into()), Int(7), Null]]
    );
    assert_eq!(
        db.execute_one(
            "select case when i=2 then error(concat('row ',i)) else i end from range(3) t(i)"
        )
        .err()
        .unwrap(),
        "Invalid Input Error: row 2"
    );
}

#[test]
fn null_typed_variable_names_bind_without_evaluating() {
    let mut db = Session::default();
    let result = db
        .execute_one("select if(true, 1, getvariable(error('dead'))), getvariable(error('unused'))")
        .unwrap();
    assert_eq!(result.rows, [vec![Int(1), Null]]);
    assert!(
        db.execute_one("select getvariable(error(missing))")
            .is_err()
    );
}

#[test]
fn projected_errors_follow_input_filters() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select count(*), sum(x) from (
            select case when i>=4096 then error('extra') else i end as x
            from range(6000) t(i) where i<>2047 and i<4096
         )",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![BigInt(4095), HugeInt(8384513)]]);
    assert_eq!(
        db.execute_one("select x from (select error(msg) as x from (values ('live')) t(msg))")
            .err()
            .unwrap(),
        "Invalid Input Error: live"
    );
}

#[test]
fn error_binds_even_without_a_live_row() {
    let mut db = Session::default();
    for sql in [
        "select if(true, 1, error(missing))",
        "select case when false then error(1) end",
        "select error(i) from range(0) t(i)",
        "select error()",
        "select error('a','b')",
        "select error(msg) from (values ('a',1)) t(msg,i) group by i",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert!(
        db.execute_one("select error('unused') from range(0)")
            .unwrap()
            .rows
            .is_empty()
    );
}

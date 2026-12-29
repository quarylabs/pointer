use pointer::{Session, Value::*};

#[test]
fn scalar_preserves_type_and_nulls() {
    let mut db = Session::default();
    db.execute(
        "create table t as select (select 'text' where false) as s;
                insert into t values ('other');",
    )
    .unwrap();
    let result = db
        .execute_one(
            "select s, (select null), (select s from t where s is not null)
         from t order by s nulls first",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Null, Null, Text("other".into())],
            vec![Text("other".into()), Null, Text("other".into())]
        ]
    );
}

#[test]
fn check_width_even_when_empty_and_cardinality_after_limit() {
    let mut db = Session::default();
    for sql in ["select (select 1, 2 where false)", "select (values (1, 2))"] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .to_string()
                .contains("must return one column")
        );
    }
    for sql in [
        "select (values (1), (1))",
        "select (select null union all select null)",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .to_string()
                .contains("More than one row returned")
        );
    }
    assert_eq!(
        db.execute_one("select 2 + (values (1), (3) order by 1 desc limit 1), (select 1 limit 0)")
            .unwrap()
            .rows,
        [vec![Int(5), Null]]
    );
}

#[test]
fn nested_inputs_bind_in_their_own_scope() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one(
            "select i, (select min(i) from (values (0),(1)) u(i)) from (values (2),(3)) t(i)
        where i in (select (values (2))) group by i"
        )
        .unwrap()
        .rows,
        [vec![Int(2), Int(0)]]
    );
    assert!(
        db.execute_one("select (select t.i) from range(2) t(i)")
            .is_err()
    );
    let sql = format!("select {}1{}", "(select ".repeat(26), ")".repeat(26));
    assert!(db.execute_one(&sql).is_err());
}

#[test]
fn exists_checks_rows_not_width_or_nullness() {
    let result = Session::default()
        .execute_one(
            "select exists(select null, null), not exists(select 1 where false),
            exists(values (1), (2)), exists(select 1 limit 0)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Bool(true), Bool(true), Bool(true), Bool(false)]]
    );
}

#[test]
fn mutations_read_once_before_writing() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1), (2);
        update t set i=i+(select min(i) from t);",
    )
    .unwrap();
    assert!(db.execute_one("update t set i=(select i from t)").is_err());
    assert_eq!(
        db.execute_one("select i from t order by i").unwrap().rows,
        [vec![Int(2)], vec![Int(3)]]
    );
    db.execute_one("delete from t where i=(select min(i) from t)")
        .unwrap();
    assert_eq!(
        db.execute_one("select i from t").unwrap().rows,
        [vec![Int(3)]]
    );
}

#[test]
fn scalar_inputs_reuse_membership_coercions() {
    let result = Session::default()
        .execute_one(
            "select (select null) in [], (select 1.4) in [2, '1.4'],
                (values (true), (2) limit 1), (select 1) in (values (true), (2))",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Bool(false), Bool(false), Int(1), Bool(true)]]
    );
}

#[test]
fn mixed_scalar_and_exists_inputs_are_coerced_before_sorting() {
    let result = Session::default()
        .execute_one(
            "select (values (2), (true) order by 1 limit 1),
                exists(select true union all select 2 order by 1 desc limit 1)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(1), Bool(true)]]);
}

#[test]
fn from_first_scalar_keeps_qualify_windows_local() {
    let result = Session::default()
        .execute_one(
            "select row_number() over(order by i) as rn from range(3) t(i)
             qualify rn = (from range(3) u(j) select j qualify row_number() over(order by j)=2)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(1)]]);
}

#[test]
fn exists_coerces_trailing_string_literals_but_not_varchar_columns() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select exists(values (1), ('2'))")
            .unwrap()
            .rows,
        [vec![Bool(true)]]
    );
    for sql in [
        "select exists(values ('2'), (1))",
        "select exists(values (1), ('bad'))",
        "select exists(values (1), ('2'::varchar))",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn scalar_union_with_parenthesized_first_branch() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select ((select 1) union all select 2 order by 1 limit 1),
                    ((values (1)) union all select 2 order by 1 desc limit 1),
                    exists((select 1 where false) union all select 2),
                    ((select 1) + 2), ((select 4))",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Int(1), Int(2), Bool(true), Int(3), Int(4)]]
    );
    assert!(
        db.execute_one("select ((select 1) union all select 2)")
            .unwrap_err()
            .contains("More than one row returned")
    );
}

#[test]
fn scalar_first_list_item_is_not_a_grouped_query() {
    let result = Session::default()
        .execute_one("select 2 in ((select 1), 2), 3 in (((select 1) + 2), 4)")
        .unwrap();
    assert_eq!(result.rows, [vec![Bool(true), Bool(true)]]);
}

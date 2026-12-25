use pointer::{Session, Value};

#[test]
fn array_casts_preserve_nulls_and_dimensions() {
    let mut db = Session::default();
    let result=db.execute_one("select [[1, null], [3,4]]::double[2][2], array[1,2]::int[2]::varchar[], null::int[2], array_value(1,2)::varchar").unwrap();
    let row = &result.rows[0];
    assert_eq!(row[0].to_string(), "[[1.0, NULL], [3.0, 4.0]]");
    assert_eq!(row[1].to_string(), "[1, 2]");
    assert_eq!(row[2], Value::Null);
    assert_eq!(row[3], Value::Text("[1, 2]".into()));
}

#[test]
fn invalid_array_casts_do_not_publish_partial_writes() {
    let mut db = Session::default();
    db.execute("create table a(v int[2]);insert into a values ([1,2]), (NULL)")
        .unwrap();
    for sql in [
        "insert into a values ([3,4]),([5])",
        "update a set v = ['1','bad']",
        "alter table a alter v type int[3]",
        "select cast([[1,2],[3]] as int[2][2])",
        "select array_value(1,2)::int[3]",
        "select [1,2,3]::int[2]",
        "select 1::int[1]",
        "select array_value()",
        "create table bad(v int[0])",
        "create table bad(v int[-1])",
        "create table bad(v int[100001])",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    let rows = db.execute_one("select v from a order by v").unwrap().rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0].to_string(), "[1, 2]");
    assert_eq!(rows[1][0], Value::Null);
}

#[test]
fn array_width_survives_ctas_and_list_conversion() {
    let mut db = Session::default();
    db.execute(
        "create table a as select array_value(i, i+1) as v from range(2) t(i);
        create table l as select v::int[] as v from a;
        insert into l values ([1])",
    )
    .unwrap();
    assert!(db.execute_one("insert into a select * from l").is_err());
    let rows = db
        .execute_one("select v, count(*) from a group by v order by v")
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0].to_string(), "[0, 1]");
    assert_eq!(rows[1][0].to_string(), "[1, 2]");
}

#[test]
fn array_text_and_try_cast() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select ['NULL',NULL,'a,b','']::varchar[4]::varchar::varchar[4],
        try_cast('[NULL,[1],[abc],[1,2]]' as int[1][4]),
        try_cast([1] as int[2]),[1,NULL]::int[2]>array_value(1,2)",
        )
        .unwrap()
        .rows;
    assert_eq!(rows[0][0].to_string(), "['NULL', NULL, 'a,b', '']");
    assert_eq!(rows[0][1].to_string(), "[NULL, [1], [NULL], NULL]");
    assert_eq!(rows[0][2], Value::Null);
    assert_eq!(rows[0][3], Value::Bool(true));
    assert!(
        db.execute_one("select try_cast([2147483647+1] as int[1])")
            .is_err()
    );
}

#[test]
fn fixed_values_are_distinct_from_list_literals() {
    let row = Session::default()
        .execute_one("select array_value(1, null), [1, null]")
        .unwrap()
        .rows
        .remove(0);
    let [Value::Sequence(a), Value::Sequence(l)] = row.as_slice() else {
        panic!("expected sequences")
    };
    assert!(a.is_array());
    assert!(!l.is_array());
    assert_eq!(a.as_slice(), &[Value::Int(1), Value::Null]);
    assert_ne!(a, l);
}

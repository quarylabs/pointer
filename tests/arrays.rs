use pointer::{Session, Value};

#[test]
fn bignum_vectors_promote_to_double() {
    let result = Session::default()
        .execute_one(
            "select list_cosine_similarity([3,4]::bignum[],[4,3]),
                list_cosine_distance([1]::bignum[],[1]::float[]),
                array_cosine_similarity([1]::bignum[1],[1]::float[1]),
                array_cosine_similarity([1]::bignum[1],[1]::decimal(10,2)[1]),
                array_cosine_distance([1]::int[1],[1]::uhugeint[1]),
                isnan(1::bignum)",
        )
        .unwrap();
    assert_eq!(
        result.rows[0],
        [
            Value::Real(0.96),
            Value::Real(0.0),
            Value::Real(1.0),
            Value::Real(1.0),
            Value::Real(0.0),
            Value::Bool(false)
        ]
    );
}

#[test]
fn cosine_scales_each_vector_in_its_bound_precision() {
    let result = Session::default()
        .execute_one(
            "select array_cosine_similarity([1e-45,0]::float[2], [1e30,0]::float[2]),
                    array_cosine_distance([1e308,1e308]::double[2], [-1e308,-1e308]::double[2]),
                    list_cosine_similarity([1e-320,0], [1e-320,0]),
                    list_cosine_distance([1e-320,-1e-320], [1e308,1e308]),
                    list_cosine_similarity([1,2,3]::float[], [4,5,6]),
                    array_cosine_distance([1,2,3]::float[3], [4,5,6]::double[3])",
        )
        .unwrap();
    assert_eq!(
        result.rows[0],
        [
            Value::Float(1.0),
            Value::Real(2.0),
            Value::Real(1.0),
            Value::Real(1.0),
            Value::Float(0.9746319),
            Value::Real(0.025368153802923787),
        ]
    );
}

#[test]
fn cosine_distinguishes_undefined_and_missing_vectors() {
    let mut db = Session::default();
    db.execute(
        "create table vectors(id int, v double[2]);
         insert into vectors values (1,[0,0]), (2,['NaN'::double,1]),
              (3,[1,'inf'::double]), (4,[1,2]), (5,NULL)",
    )
    .unwrap();
    let result = db
        .execute_one(
            "select isnan(array_cosine_similarity(v,[1,2]::double[2])),
                isnan(list_cosine_distance([1,2],v)) from vectors order by id",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [Some(true), Some(true), Some(true), Some(false), None].map(|v| vec![
            v.map_or(
                Value::Null,
                Value::Bool
            );
            2
        ])
    );
    assert_eq!(
        db.execute_one("select list_cosine_similarity([],[]), isnan('inf'::float), isnan(NULL)")
            .unwrap()
            .rows[0],
        [Value::Null, Value::Bool(false), Value::Null]
    );
}

#[test]
fn cosine_validates_dimensions_types_and_null_elements() {
    let mut db = Session::default();
    for (sql, detail) in [
        (
            "array_cosine_distance([1]::float[1],[1,2]::float[2])",
            "same size",
        ),
        (
            "array_cosine_similarity([1]::int[1],[1]::int[1])",
            "FLOAT or DOUBLE",
        ),
        ("array_cosine_similarity([1e0],[1e0])", "arrays"),
        (
            "list_cosine_distance([1],[1,2])",
            "left length '1' and right length '2'",
        ),
        (
            "array_cosine_similarity([NULL]::float[1],[1]::float[1])",
            "left argument can not contain NULL",
        ),
        (
            "list_cosine_similarity([1],[NULL])",
            "right argument can not contain NULL",
        ),
    ] {
        let err = db.execute_one(&format!("select {sql}")).err().unwrap();
        assert!(err.to_string().contains(detail), "{sql}: {err}");
    }
}

#[test]
fn restart_preserves_fixed_width_and_timestamp_array_defaults() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table events(id int, times timestamp[2] default array_value(timestamp 'epoch', NULL));
         insert into events(id) values (1)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute_one("insert into events(id) values (2)").unwrap();
    assert!(
        db.execute_one("insert into events values (3, [timestamp 'epoch'])")
            .is_err()
    );
    let rows = db
        .execute_one("select times, count(*) from events group by times")
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 1);
    assert!(matches!(rows[0][0], Value::Array(_)));
    assert_eq!(rows[0][0].to_string(), "['1970-01-01 00:00:00', NULL]");
    assert_eq!(rows[0][1].to_string(), "2");
}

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
        .execute_one(
            "select array_value(1, null), [1, null],
        typeof([1,2]::int[2]), typeof([[1,2]]::int[2][])",
        )
        .unwrap()
        .rows
        .remove(0);
    assert!(matches!(row[0], Value::Array(_)));
    assert!(matches!(row[1], Value::List(_)));
    assert_eq!(row[2].to_string(), "INTEGER[2]");
    assert_eq!(row[3].to_string(), "INTEGER[2][]");
}

#[test]
fn list_operations_cannot_change_a_fixed_width_in_place() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select typeof(array_value(1,2)[1:1]),
        typeof(list_append(array_value(1,2),3)), typeof(array_value(1,2)||array_value(3,4)),
        array_value(1,2)[-1], typeof(null::int[1][][2][][3][4])",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows[0].iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            "INTEGER[]",
            "INTEGER[]",
            "INTEGER[]",
            "2",
            "INTEGER[1][][2][][3][4]"
        ]
    );
    assert!(
        db.execute_one("values ([null]::int[1]),([1]::int[1]),(['x']::varchar[1]) order by 1")
            .is_err()
    );
}

#[test]
fn array_text_can_contain_variable_length_dimensions() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select '[[1,2],[3]]'::integer[][2],
        try_cast('[[[1], [bad]], NULL]' as integer[1][][2])",
        )
        .unwrap()
        .rows;
    assert_eq!(rows[0][0].to_string(), "[[1, 2], [3]]");
    assert_eq!(rows[0][1].to_string(), "[[[1], [NULL]], NULL]");
    assert!(db.execute_one("select '[1,2]'::integer[]").is_err());
}

#[test]
fn boolean_array_text_preserves_nulls_and_rejects_invalid_elements() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            "select array_value(true,false,NULL)::varchar::boolean[3],
        try_cast('[YeS, off, invalid]' as boolean[3])",
        )
        .unwrap()
        .rows;
    assert_eq!(rows[0][0].to_string(), "[true, false, NULL]");
    assert_eq!(rows[0][1], rows[0][0]);
    assert!(db.execute_one("select '[bad]'::boolean[1]").is_err());
}

#[test]
fn described_array_default_preserves_shape() {
    let mut db = Session::default();
    db.execute(
        "set variable v = array_value(1, NULL);
         create table t(x integer[2] default getvariable('v'))",
    )
    .unwrap();
    let description = db.execute_one("describe t").unwrap();
    let default = &description.rows[0][4];
    let result = db
        .execute_one(&format!("select {default}, typeof({default})"))
        .unwrap();
    assert_eq!(result.rows[0][0].to_string(), "[1, NULL]");
    assert_eq!(result.rows[0][1].to_string(), "INTEGER[2]");
}

#[test]
fn windows_reject_incompatible_arrays_after_a_null_child() {
    for clause in ["order by", "partition by"] {
        let sql = format!(
            "select row_number() over ({clause} x) from
             (values ([null]::int[1]), ([1]::int[1]), (['a']::varchar[1])) a(x)"
        );
        assert_eq!(
            Session::default().execute_one(&sql).unwrap_err(),
            "incompatible list sort types"
        );
    }
}

#[test]
fn described_nonfinite_array_default_is_reusable_sql() {
    let mut db = Session::default();
    db.execute(
        "set variable v = array_value('NaN'::double, 'Infinity'::double, '-Infinity'::double);
         create table t(x double[3] default getvariable('v'))",
    )
    .unwrap();
    let default = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    let result = db
        .execute_one(&format!("select {default}, typeof({default})"))
        .unwrap();
    assert_eq!(result.rows[0][0].to_string(), "[NaN, inf, -inf]");
    assert_eq!(result.rows[0][1].to_string(), "DOUBLE[3]");
}

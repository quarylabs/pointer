use pointer::{Session, Value};

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn length_does_not_truncate_pad_or_change_the_stored_type() {
    let mut db = Session::default();
    db.execute(
        "create table t(a varchar(1), b char(10), c text(0) default 123::varchar(1));
         insert into t(a,b) values ('café', 'x');
         alter table t add column d string(-1) default 'long'",
    )
    .unwrap();
    let schema = db.execute_one("describe t").unwrap();
    assert!(schema.rows.iter().all(|row| row[1] == text("VARCHAR")));
    assert_eq!(schema.rows[2][4], text("CAST(123 AS VARCHAR(1))"));
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![text("café"), text("x"), text("123"), text("long")]]
    );
    let out = db
        .execute_one("select t.a::char(2), cast(NULL as TEXT(03)), 123::varchar(0) from t")
        .unwrap();
    assert_eq!(
        out.names,
        [
            "CAST(t.a AS VARCHAR(2))",
            "CAST(NULL AS TEXT(03))",
            "CAST(123 AS VARCHAR(0))"
        ]
    );
    assert_eq!(out.rows, [vec![text("café"), Value::Null, text("123")]]);
}

#[test]
fn accepts_duckdb_character_spellings_and_signed_bigint_lengths() {
    let mut db = Session::default();
    for ty in [
        "varchar()",
        "char varying(1,)",
        "character(0)",
        "character varying(-2)",
        "national char(2)",
        "national character varying(1)",
        "nchar varying(1)",
        "nvarchar(9223372036854775807)",
        "bpchar(-9223372036854775808)",
        "string((1))",
        "text(1_000)",
    ] {
        let out = db
            .execute_one(&format!("select cast('abc' as {ty}), 123::{ty}"))
            .unwrap();
        assert_eq!(out.rows, [vec![text("abc"), text("123")]], "{ty}");
    }
}

#[test]
fn rejects_invalid_lengths_in_declarations_and_both_cast_forms() {
    for ty in [
        "varchar(1,2)",
        "text(1.0)",
        "char(1e2)",
        "varchar(+1)",
        "varchar(null)",
        "varchar(1+2)",
        "varchar(true)",
        "string('10')",
        "varchar(1 _0)",
        "varchar(1__0)",
        "varchar(9223372036854775808)",
        "varchar(-9223372036854775809)",
        "int(2)",
    ] {
        for query in [
            format!("create table t(a {ty})"),
            format!("select cast(null as {ty})"),
            format!("select 'abc'::{ty}"),
        ] {
            assert!(Session::default().execute_one(&query).is_err(), "{query}");
        }
    }
}

#[test]
fn cast_labels_bind_case_insensitively_without_colliding_in_storage() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            r#"select "cast(1 as varchar(2))" from
        (select 1::varchar(2) order by "CAST(1 AS VARCHAR(2))")"#,
        )
        .unwrap();
    assert_eq!(out.rows, [vec![text("1")]]);
    let err = db
        .execute_one("create table t as select 'a'::varchar(2), 'A'::varchar(2)")
        .unwrap_err();
    assert!(err.contains("duplicate column"));
}

#[test]
fn bare_text_casts_keep_existing_projection_names() {
    let mut db = Session::default();
    let out = db
        .execute_one("select expr0 from (select 1::text)")
        .unwrap();
    assert_eq!(out.rows, [vec![text("1")]]);
}

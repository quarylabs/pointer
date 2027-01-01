use pointer::{Session, Value::Int};

#[test]
fn single_quoted_relation_and_column_aliases() {
    let mut db = Session::default();
    db.execute("create table integers(i int); insert into integers values (1)")
        .unwrap();
    for sql in [
        "select t.k from integers as 't'('k')",
        "select t.k from integers t('k')",
        "select t.i from integers as 'T'",
        "with t('k') as (select 1) select t.k from t",
        r#"select "a'b".k from (values (0, 1)) as 'A''B'(j, 'K')"#,
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Int(1)]], "{sql}");
    }
    for sql in [
        "select * from integers 't'",
        "select * from integers as ''",
        "update integers as 't' set i = t.i",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn single_quoted_sources_resolve_only_catalog_tables() {
    let mut db = Session::default();
    db.execute("create table integers(i int); insert into integers values (1)")
        .unwrap();
    for sql in [
        "select integers.i from 'InTeGers'",
        "select t.k from 'integers' as 't'('k')",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Int(1)]], "{sql}");
    }
    assert!(db.execute_one("select * from 'integers' 't'").is_err());
    for name in ["missing", "data.csv", "main.integers"] {
        assert_eq!(
            db.execute_one(&format!("select * from '{name}'"))
                .unwrap_err(),
            format!("unknown table {name}")
        );
    }
}

#[test]
fn implicit_table_aliases_accept_nonreserved_keywords() {
    let mut db = Session::default();
    for alias in ["days", "HOURS", "Format", "timestamp", "rows", "abs"] {
        let sql = format!(
            "select {alias}.n from (select i as n from (values (0),(1),(2)) tbl(i)) {alias}
             where {alias}.n = 1"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Int(1)]]);
    }
    assert!(db.execute_one("select 1 days").is_err());
}

#[test]
fn aliases_keep_clause_boundaries_and_column_lists() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1);
                update t set i=2; update t hours set i=hours.i+1",
    )
    .unwrap();
    let out = db
        .execute_one(
            r#"select days.n from t DaYs(n) left join (values (3)) "join"(k)
           on days.n = "join".k where "join".k = 3 order by 1 limit 1"#,
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(3)]]);
    for word in [
        "where",
        "join",
        "qualify",
        "returning",
        "union",
        "select",
        "null",
    ] {
        assert!(
            db.execute_one(&format!("select * from t {word}")).is_err(),
            "{word}"
        );
    }
}

use pointer::Session;

#[test]
fn wide_projections_still_charge_shared_result_cells() {
    let mut db = Session::default();
    let err = db
        .execute_one(
            "select stats(1), stats(2), stats(3), stats(4), stats(5)
        from range(250000) limit 1",
        )
        .unwrap_err();
    assert!(err.contains("materialization limit"));
}

#[test]
fn repeated_summary_shares_one_payload() {
    let mut db = Session::default();
    assert_eq!(
        row(
            &mut db,
            "select s.min, s.max from (select stats(i) s from range(250000) t(i) limit 1)"
        ),
        ["0", "249999"]
    );
}

#[test]
fn skipped_stats_do_not_raise_execution_errors() {
    let mut db = Session::default();
    assert_eq!(
        row(
            &mut db,
            "select case when false then stats(1 // 0).min else 3 end"
        ),
        ["3"]
    );
    assert_eq!(
        row(&mut db, "select typeof(stats(1 // 0).min)"),
        ["INTEGER"]
    );
    assert!(db.execute_one("select stats(1 // 0)").is_err());
}

fn row(session: &mut Session, sql: &str) -> Vec<String> {
    let out = session.execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn stats_follow_defaults_and_writes() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1),(2);
                alter table t add column if not exists u varchar default 'seed'",
    )
    .unwrap();
    let query = "select s.min,s.max,s.has_null,s.has_no_null,s.approx_unique
                 from (select stats(u) s from t limit 1)";
    assert_eq!(row(&mut db, query), ["seed", "seed", "false", "true", "1"]);
    db.execute("insert into t values (3,'apple'),(4,'zoo'),(5,NULL),(6,'apple')")
        .unwrap();
    assert_eq!(row(&mut db, query), ["apple", "zoo", "true", "true", "3"]);
    db.execute("update t set u = 'seed' where i=4; delete from t where i=5")
        .unwrap();
    assert_eq!(row(&mut db, query), ["apple", "seed", "false", "true", "2"]);
}

#[test]
fn nested_children_include_parent_nulls() {
    let mut db = Session::default();
    db.execute(
        "create table t(s struct(a struct(b int), c int));
        insert into t values ({a:{b:7},c:null}), (null), ({a:{b:-2},c:null})",
    )
    .unwrap();
    assert_eq!(
        row(
            &mut db,
            "select s.has_null,s.child_stats.a.child_stats.b.min,
        s.child_stats.a.child_stats.b.has_null,s.child_stats.c.has_no_null
        from (select stats(s) s from t limit 1)"
        ),
        ["true", "-2", "true", "false"]
    );
    assert_eq!(
        row(
            &mut db,
            "select stats(s['a'].b).max, stats({x:s.c}).child_stats.x.has_null
        from t limit 1"
        ),
        ["7", "true"]
    );
    assert_eq!(
        row(
            &mut db,
            "select stats(null::row(i int)).has_null,
        stats({i:3,j:4}).child_stats.j.min"
        ),
        ["true", "4"]
    );
}

#[test]
fn stats_are_projection_constants_not_aggregates() {
    let mut db = Session::default();
    db.execute("create table t(i int)").unwrap();
    assert!(
        db.execute_one("select stats(i) from t")
            .unwrap()
            .rows
            .is_empty()
    );
    db.execute("insert into t values (1),(5),(null)").unwrap();
    assert_eq!(
        db.execute_one("select stats(i) from t").unwrap().rows.len(),
        3
    );
    assert_eq!(
        row(
            &mut db,
            "select stats(i+2).max,stats(i).has_null from t where i=1"
        ),
        ["3", "false"]
    );
    assert_eq!(
        row(
            &mut db,
            "select stats(i+2).max,stats(i).has_null from t limit 1"
        ),
        ["7", "true"]
    );
    assert_eq!(
        row(
            &mut db,
            "select s.min, s.max_string_length, s.has_unicode from
        (select stats('ü') s)"
        ),
        [r"\xC3\xBC", "2", "true"]
    );
    for bad in [
        "select stats()",
        "select stats(1,2)",
        "select stats(missing)",
        "select stats(1).no_such_field",
        "select stats(stats(1))",
    ] {
        assert!(db.execute_one(bad).is_err(), "{bad}");
    }
}

#[test]
fn empty_scans_keep_column_statistics_fields() {
    let mut db = Session::default();
    db.execute("create table t(i int, v varchar); insert into t values (1, 'a')")
        .unwrap();
    let projection = "select stats(i).approx_unique, stats(v).max_string_length from t";
    assert!(
        db.execute_one(&format!("{projection} where i=8"))
            .unwrap()
            .rows
            .is_empty()
    );
    let create = format!("create table if not exists summaries as {projection}");
    db.execute_one(&create).unwrap();
    db.execute_one(&create).unwrap();
    assert_eq!(row(&mut db, "select * from summaries"), ["1", "1"]);
}

#[test]
fn null_text_has_no_minimum_length() {
    let mut db = Session::default();
    db.execute("create table t(v varchar); insert into t values (null)")
        .unwrap();
    let query =
        "select stats(v).min_string_length, typeof(stats(v).min_string_length) from t limit 1";
    assert_eq!(row(&mut db, query), ["NULL", "UBIGINT"]);
    db.execute_one("insert into t values ('')").unwrap();
    assert_eq!(row(&mut db, query), ["0", "UBIGINT"]);
}

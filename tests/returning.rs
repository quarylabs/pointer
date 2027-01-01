use pointer::{Session, Value::*};

#[test]
fn only_direct_insert_values_orders_by_destination_type() {
    let mut db = Session::default();
    db.execute("create table t(i varchar)").unwrap();
    for (source, expected) in [
        ("values (2),(10)", "10"),
        ("select * from (values (2),(10)) v", "2"),
        ("values (2) union all values (10)", "2"),
    ] {
        let sql = format!("insert into t {source} order by 1 limit 1 returning *");
        assert_eq!(
            db.execute_one(&sql).unwrap().rows,
            [vec![Text(expected.into())]]
        );
    }
    assert_eq!(
        db.execute_one("values (2),(10) order by 1 limit 1")
            .unwrap()
            .rows,
        [vec![Int(2)]]
    );
}

#[test]
fn ordered_values_casts_all_candidates_in_insert_column_order() {
    let mut db = Session::default();
    db.execute("create table t(i varchar, j int, k int default 7)")
        .unwrap();
    let out = db
        .execute_one("insert into t(j,i) values ('10',2),('2',10) order by 1 limit 1 returning *")
        .unwrap();
    assert_eq!(out.rows, [vec![Text("10".into()), Int(2), Int(7)]]);
    assert!(
        db.execute_one("insert into t(j) values ('2'),('z') order by 1 limit 1")
            .is_err()
    );
    db.execute_one("insert into t(j) values ('z') order by 1 limit 0")
        .unwrap();
    assert_eq!(db.execute_one("select * from t").unwrap().rows, out.rows);
}

#[test]
fn insert_projects_stored_values_and_select_reads_pre_insert_rows() {
    let mut db = Session::default();
    db.execute("create table t(a int, b int default 7, c varchar)")
        .unwrap();
    let out = db
        .execute_one(
            "insert into t(c,a) values ('x','2'),(NULL,'4') returning t.*, a+b as total, c",
        )
        .unwrap();
    assert_eq!(out.names, ["a", "b", "c", "total", "c"]);
    assert_eq!(
        out.rows,
        [
            vec![Int(2), Int(7), Text("x".into()), Int(9), Text("x".into())],
            vec![Int(4), Int(7), Null, Int(11), Null],
        ]
    );
    let out = db
        .execute_one("insert into t(a) select a+1 from t returning a,b")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(3), Int(7)], vec![Int(5), Int(7)]]);
}

#[test]
fn update_projects_simultaneous_assignments_and_delete_projects_removed_rows() {
    let mut db = Session::default();
    db.execute("create table t(a int,b int); insert into t values (1,2),(3,4),(5,6)")
        .unwrap();
    let out = db
        .execute_one("update t set a=b,b=a where a<>3 returning *,t.a-b as diff")
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Int(2), Int(1), Int(1)], vec![Int(6), Int(5), Int(1)]]
    );
    let out = db
        .execute_one("delete from t where b>1 returning b,a,42")
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Int(4), Int(3), Int(42)], vec![Int(5), Int(6), Int(42)]]
    );
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(2), Int(1)]]
    );
}

#[test]
fn empty_mutations_still_bind_returning() {
    let mut db = Session::default();
    db.execute("create table t(a int)").unwrap();
    for stmt in [
        "insert into t select * from t",
        "update t set a=1",
        "delete from t",
    ] {
        let out = db
            .execute_one(&format!("{stmt} returning *,a as k"))
            .unwrap();
        assert_eq!(out.names, ["a", "k"]);
        assert!(out.rows.is_empty());
        for invalid in ["missing", "other.*", "sum(a)", ""] {
            assert!(
                db.execute_one(&format!("{stmt} returning {invalid}"))
                    .is_err()
            );
        }
    }
}

#[test]
fn late_projection_errors_do_not_publish_partial_changes() {
    let mut db = Session::default();
    db.execute("create table t(a int,b varchar); insert into t values (1,'2'),(3,'bad')")
        .unwrap();
    let before = db.execute_one("select * from t").unwrap().rows;
    for stmt in [
        "insert into t values (4,'5'),(6,'bad')",
        "update t set a=a+1",
        "delete from t",
    ] {
        assert!(
            db.execute_one(&format!("{stmt} returning a,cast(b as int)"))
                .is_err()
        );
        assert_eq!(db.execute_one("select * from t").unwrap().rows, before);
    }
}

#[test]
fn transaction_returns_local_rows_without_publishing_them() {
    let mut db = Session::default();
    db.execute("create table t(a int); begin; insert into t values (1)")
        .unwrap();
    let mut other = db.connect();
    assert_eq!(
        db.execute_one("delete from t returning *").unwrap().rows,
        [vec![Int(1)]]
    );
    assert_eq!(
        db.execute_one("insert into t values (2) returning a")
            .unwrap()
            .rows,
        [vec![Int(2)]]
    );
    assert!(
        other
            .execute_one("select * from t")
            .unwrap()
            .rows
            .is_empty()
    );
    db.execute("rollback").unwrap();
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
}

#[test]
fn update_returns_cast_values_even_for_unchanged_rows() {
    let mut db = Session::default();
    db.execute("create table t(a int); insert into t values (1),(2),(NULL)")
        .unwrap();
    let out = db.execute_one("update t set a='2' returning a").unwrap();
    assert_eq!(out.rows, [vec![Int(2)], vec![Int(2)], vec![Int(2)]]);
}

#[test]
fn returning_respects_constraints_and_restores_keys_on_projection_failure() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, v varchar unique);
                insert into t values (1,'2'),(2,'bad')",
    )
    .unwrap();
    let before = db.execute_one("select * from t").unwrap().rows;
    for sql in [
        "insert into t values (3,'3'),(1,'4') returning *",
        "update t set id=3 returning *",
        "update t set id=id+10,v='same' returning id",
        "update t set id=id+10 returning id,cast(v as int)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
        assert_eq!(db.execute_one("select * from t").unwrap().rows, before);
    }
    let out = db.execute_one("update t set id=3-id returning id").unwrap();
    assert_eq!(out.rows, [vec![Int(2)], vec![Int(1)]]);
}

#[test]
fn returning_excludes_ignored_inserts_and_projects_only_updated_targets() {
    let mut db = Session::default();
    db.execute("create table t(id int primary key, v int); insert into t values (1,10)")
        .unwrap();
    let inserted = db
        .execute_one("insert into t values (1,11),(2,20),(2,21) on conflict do nothing returning *")
        .unwrap();
    assert_eq!(inserted.rows, [vec![Int(2), Int(20)]]);
    let updated = db.execute_one("update t as Dst set v=src.v+1 from t src where dst.id=src.id+1 returning dst.*, dst.v+1").unwrap();
    assert_eq!(updated.rows, [vec![Int(2), Int(11), Int(12)]]);
    assert!(
        db.execute_one("update t as dst set v=src.v from t src returning src.v")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select v from t where id=2").unwrap().rows,
        [vec![Int(11)]]
    );
}

#[test]
fn direct_values_binds_order_names_in_insert_column_order() {
    let mut db = Session::default();
    db.execute("create table t(col0 int, b varchar)").unwrap();
    for (key, expected) in [
        ("col0", vec![Int(1), Text("2".into())]),
        ("b", vec![Int(3), Text("10".into())]),
    ] {
        let sql =
            format!("insert into t(b,col0) values (2,1),(10,3) order by {key} limit 1 returning *");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [expected]);
    }
}

#[test]
fn boolean_values_sort_after_numeric_conversion() {
    let mut db = Session::default();
    db.execute("create table t(b boolean)").unwrap();
    let out = db
        .execute_one("insert into t values (false),(2) order by 1 limit 1 returning *")
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(false)]]);
    let out = db
        .execute_one("insert into t values (-2),(0),(0.1) order by 1 returning *")
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Bool(false)], vec![Bool(true)], vec![Bool(true)]]
    );
}

#[test]
fn with_values_orders_the_source_before_the_insert_cast() {
    let mut db = Session::default();
    db.execute("create table t(i varchar)").unwrap();
    let out = db
        .execute_one(
            "insert into t with x(n) as (values (10))
         values (2),((select n from x)) order by col0 limit 1 returning *",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Text("2".into())]]);
}

#[test]
fn direct_values_does_not_coerce_literals_through_a_common_integer_type() {
    let mut db = Session::default();
    db.execute("create table t(v varchar); create table u(v int)")
        .unwrap();
    for (sql, expected) in [
        (
            "insert into t values (1),('002') order by 1 limit 1 returning *",
            Text("002".into()),
        ),
        (
            "insert into t values (true),(2) order by 1 limit 1 returning *",
            Text("2".into()),
        ),
        (
            "insert into u values (true),(2) order by 1 limit 1 returning *",
            Int(1),
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![expected]]);
    }
}

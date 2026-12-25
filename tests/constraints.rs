use pointer::{Session, Value};

fn rejected(db: &mut Session, sql: &str, reason: &str) {
    let err = db.execute_one(sql).unwrap_err().to_string();
    assert!(err.contains(reason), "{sql}: {err}");
}

#[test]
fn ordered_primary_keys_check_the_entire_append() {
    use pointer::{Conflict, Error, Violation};

    let mut db = Session::default();
    db.execute(
        "create table t(v int, id int primary key);
         insert into t select 0, range from range(100000);
         insert into t values (0,100000),(0,100001)",
    )
    .unwrap();
    for (values, expected) in [
        ("(0,100001),(0,100002)", Conflict::Existing),
        ("(0,-3),(0,-2),(0,-3)", Conflict::Batch),
        ("(0,-3),(0,-3),(0,42)", Conflict::Existing),
        ("(0,null),(0,42)", Conflict::Existing),
        ("(0,100002),(0,100003),(0,100002)", Conflict::Batch),
    ] {
        let err = db
            .execute_one_detailed(&format!("insert into t values {values}"))
            .unwrap_err();
        assert!(
            matches!(err, Error::Constraint(Violation::Duplicate { conflict, .. }) if conflict == expected)
        );
    }
    rejected(
        &mut db,
        "insert into t values (0,100002),(0,null)",
        "NOT NULL",
    );
    db.execute("insert into t values (0,100003),(0,100002)")
        .unwrap();
    assert_eq!(
        db.execute_one("select id from t where id >= 100002 order by id")
            .unwrap()
            .rows,
        [vec![Value::Int(100002)], vec![Value::Int(100003)]]
    );
}

#[test]
fn overlapping_ordered_keys_keep_original_chunk_and_local_row_indices() {
    use pointer::{Conflict, Error, Violation};

    for (last, expected, value) in [
        (2047, Conflict::Existing, "2047"),
        (2048, Conflict::Batch, "2046"),
    ] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(i int primary key);
             insert into t values (2046),({last});
             begin; update t set i=i where i=2046"
        ))
        .unwrap();
        let err = db
            .execute_one_detailed("insert into t select * from range(2049)")
            .unwrap_err();
        let Error::Constraint(Violation::Duplicate { conflict, key, .. }) = err else {
            panic!("{err}")
        };
        assert_eq!(conflict, expected);
        assert_eq!(key[0].1, value);
        db.execute_one("rollback").unwrap();
        assert_eq!(db.execute_one("select * from t").unwrap().rows.len(), 2);
    }
}

#[test]
fn late_primary_key_collision_preserves_transaction_visibility() {
    use pointer::{Conflict, Error, Violation};

    let mut db = Session::default();
    db.execute("create table t(i int primary key)").unwrap();
    for (begin, expected) in [("begin;", Conflict::Batch), ("", Conflict::Existing)] {
        db.execute(&format!(
            "{begin} insert into t select * from range(1000000)"
        ))
        .unwrap();
        let err = db
            .execute_one_detailed("insert into t values (42)")
            .unwrap_err();
        let Error::Constraint(Violation::Duplicate { conflict, key, .. }) = err else {
            panic!("{err}")
        };
        assert_eq!(conflict, expected);
        assert_eq!(key, [("i".to_owned(), "42".to_owned())]);
        if !begin.is_empty() {
            assert!(db.execute_one("select * from t where i=42").is_err());
            db.execute_one("rollback").unwrap();
            assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
        }
    }
    assert_eq!(
        db.execute_one("select * from t where i=42").unwrap().rows,
        [vec![Value::Int(42)]]
    );
}

#[test]
fn keys_bind_after_columns_and_check_cast_rows_atomically() {
    let mut db = Session::default();
    db.execute(
        "create table t(constraint pk primary key(a,b), a int, b int default 2,
                c varchar constraint uq unique, d int not null default 9);
                insert into t(a,c) values (1,'x'),(2,null),(3,null)",
    )
    .unwrap();
    let before = db.execute_one("select * from t").unwrap().rows;
    for (sql, reason) in [
        ("insert into t(a) values (5),('01')", "primary key"),
        (
            "insert into t(a) select 7 union all select 7",
            "primary key",
        ),
        ("insert into t(a,b) values (4,null)", "NOT NULL"),
        ("update t set b=null", "NOT NULL"),
        ("update t set d=null", "NOT NULL"),
        ("update t set a=8,c=null", "primary key"),
        ("update t set a=a+10,c='y'", "unique constraint"),
    ] {
        rejected(&mut db, sql, reason);
        assert_eq!(before, db.execute_one("select * from t").unwrap().rows);
    }
    db.execute(
        "update t set a=4-a; delete from t where a=3;
                insert into t(a,c) values (3,'x')",
    )
    .unwrap();
}

#[test]
fn composite_unique_skips_any_null_and_normalizes_floats() {
    let mut db = Session::default();
    db.execute(
        "create table t(a double,b int,unique(a,b));
                insert into t values (null,1),(null,1),(0,null),(0,null),(0,1),(0,2),('NaN',3)",
    )
    .unwrap();
    for sql in [
        "insert into t values ('-0',1)",
        "insert into t values ('NaN',3)",
    ] {
        rejected(&mut db, sql, "unique constraint");
    }
}

#[test]
fn schema_changes_preserve_key_slots_and_validate_existing_rows() {
    let mut db = Session::default();
    for sql in [
        "create table t(a int primary key,b int primary key)",
        "create table t(a int,unique(a,A))",
        "create table t(a int,primary key(missing))",
        "create table t(a int unique, constraint ignored check(a>0))",
    ] {
        assert!(db.execute_one(sql).is_err());
    }
    db.execute(
        "create table t(x int not null, a int, b int unique);
                insert into t values (1,1,1),(2,1,2)",
    )
    .unwrap();
    rejected(&mut db, "alter table t add primary key(a)", "Duplicate");
    db.execute(
        "delete from t where x=2; alter table t add primary key(a);
                alter table t drop x; alter table t rename column a to id",
    )
    .unwrap();
    rejected(&mut db, "alter table t drop id", "key column");
    rejected(&mut db, "alter table t alter b type double", "key column");
    rejected(&mut db, "insert into t values (1,2)", "primary key");
    rejected(&mut db, "insert into t values (2,1)", "unique constraint");
}

#[test]
fn commit_checks_merged_keys_before_publishing_any_table() {
    let mut a = Session::default();
    a.execute(
        "create table t(i int primary key, j int unique);
               create table log(i int); insert into t values (1,1),(2,2)",
    )
    .unwrap();
    let mut b = a.connect();
    for (left, right, reason) in [
        (
            "insert into t values(3,3)",
            "insert into t values(3,4)",
            "primary key",
        ),
        (
            "update t set j=5 where i=1",
            "update t set j=5 where i=2",
            "unique constraint",
        ),
        (
            "update t set i=6 where i=2",
            "insert into t values(6,7)",
            "primary key",
        ),
    ] {
        a.execute("begin").unwrap();
        b.execute("begin; insert into log values (42)").unwrap();
        a.execute_one(left).unwrap();
        b.execute_one(right).unwrap();
        a.execute("commit").unwrap();
        let expected = a.execute_one("select * from t").unwrap().rows;
        rejected(&mut b, "commit", reason);
        assert_eq!(expected, b.execute_one("select * from t").unwrap().rows);
        assert!(a.execute_one("select * from log").unwrap().rows.is_empty());
    }
}

#[test]
fn failed_statement_aborts_transaction_and_rollback_releases_keys() {
    let mut db = Session::default();
    db.execute("create table t(i int primary key); begin; insert into t values (1)")
        .unwrap();
    rejected(&mut db, "insert into t values (1)", "primary key");
    db.execute("commit; begin; insert into t values (1); rollback; insert into t values (1)")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Value::Int(1)]]
    );
}

#[test]
fn detailed_errors_distinguish_update_conflicts_and_keep_the_original_rows() {
    use pointer::{Conflict, Error, KeyKind, Violation};

    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, v int unique);
                insert into t values (1,10),(2,20),(3,30)",
    )
    .unwrap();
    let before = db.execute_one("select * from t").unwrap().rows;
    for (sql, expected_kind, expected_conflict) in [
        (
            "update t set id=2 where id=1",
            KeyKind::Primary,
            Conflict::Existing,
        ),
        (
            "update t set v=42 where id>1",
            KeyKind::Unique,
            Conflict::Batch,
        ),
    ] {
        let err = db.execute_one_detailed(sql).unwrap_err();
        let Error::Constraint(Violation::Duplicate { kind, conflict, .. }) = err else {
            panic!("unexpected error: {err}");
        };
        assert_eq!((kind, conflict), (expected_kind, expected_conflict));
        assert_eq!(before, db.execute_one("select * from t").unwrap().rows);
    }
}

#[test]
fn insert_checks_committed_keys_before_local_keys_only_within_a_chunk() {
    for (stored, expected) in [
        (
            4188162,
            r#"Duplicate key "i: 4188162" violates primary key constraint."#,
        ),
        (
            4192256,
            r#"PRIMARY KEY or UNIQUE constraint violation: duplicate key "0""#,
        ),
    ] {
        let mut db = Session::default();
        db.execute(&format!(
            "create table t(i int primary key);insert into t values ({stored})"
        ))
        .unwrap();
        // x*x-x repeats zero immediately; the committed collision is at x=2047 or 2048.
        let err = db
            .execute_one_detailed("insert into t select x*x-x from range(2049) r(x)")
            .unwrap_err();
        let pointer::Error::Constraint(v) = err else {
            panic!("{err}")
        };
        assert_eq!(v.diagnostic().1, expected);
        assert_eq!(db.execute_one("select * from t").unwrap().rows.len(), 1);
    }
}

#[test]
fn local_keys_compete_in_append_order_until_commit() {
    for setup in ["begin; insert into t values(1)", "begin; update t set i=1"] {
        let mut db = Session::default();
        db.execute("create table t(i int unique); insert into t values(2)")
            .unwrap();
        for (rows, first) in [("(3),(3),(1)", "3"), ("(1),(3),(3)", "1")] {
            db.execute(setup).unwrap();
            let err = db
                .execute_one_detailed(&format!("insert into t values {rows}"))
                .unwrap_err();
            let pointer::Error::Constraint(v) = err else {
                panic!("{err}")
            };
            assert_eq!(
                v.diagnostic().1,
                format!(r#"PRIMARY KEY or UNIQUE constraint violation: duplicate key "{first}""#)
            );
            assert!(db.execute_one("select * from t").is_err());
            db.execute_one("rollback").unwrap();
        }
        db.execute(setup).unwrap();
        db.execute_one("commit").unwrap();
        let err = db
            .execute_one_detailed("insert into t values(3),(3),(1)")
            .unwrap_err();
        let pointer::Error::Constraint(v) = err else {
            panic!("{err}")
        };
        assert_eq!(
            v.diagnostic().1,
            r#"Duplicate key "i: 1" violates unique constraint."#
        );
    }
}

#[test]
fn values_probe_committed_keys_one_vector_at_a_time() {
    let mut db = Session::default();
    db.execute("set threads=1; create table t(i int primary key); insert into t values(1)")
        .unwrap();
    let mut sql = String::from("insert into t values (null)");
    for i in 2..2048 {
        sql.push_str(&format!(",({i})"));
    }
    for (tail, expected) in [
        (
            ",(1)",
            r#"Duplicate key "i: 1" violates primary key constraint."#,
        ),
        (",(2048),(1)", "NOT NULL constraint failed: t.i"),
    ] {
        let err = db
            .execute_one_detailed(&format!("{sql}{tail}"))
            .unwrap_err();
        let pointer::Error::Constraint(v) = err else {
            panic!("{err}")
        };
        assert_eq!(v.diagnostic().1, expected);
    }
}

#[test]
fn projections_preserve_derived_union_chunks() {
    let mut db = Session::default();
    db.execute("create table t(i int primary key);insert into t values(1)")
        .unwrap();
    for source in [
        "select * from (select null union all select 1) r",
        "select x from (select * from (select null union all select 1) r(x)) s where true",
    ] {
        let err = db
            .execute_one_detailed(&format!("insert into t {source}"))
            .unwrap_err();
        let pointer::Error::Constraint(v) = err else {
            panic!("{err}")
        };
        assert_eq!(v.diagnostic().1, "NOT NULL constraint failed: t.i");
    }
}

use pointer::{Session, Value};

fn rejected(db: &mut Session, sql: &str, reason: &str) {
    let err = db.execute_one(sql).unwrap_err().to_string();
    assert!(err.contains(reason), "{sql}: {err}");
}

#[test]
fn restart_rebinds_committed_constraints_after_rollback_and_schema_changes() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(x int, a int, b int default 2, c int, d int not null, unique(c,d));
         alter table t add primary key(a,b);
         alter table t drop x;
         alter table t rename column a to id;
         insert into t(id,c,d) values (1,3,4);
         create table u(i int);
         begin; alter table u add primary key(i); rollback;
         begin; drop table t; create table t(i int)",
    )
    .unwrap();
    for _ in 0..2 {
        db = db.restart().unwrap();
        rejected(&mut db, "insert into t(id,d) values (1,5)", "primary key");
        rejected(&mut db, "insert into t values (null,2,5,6)", "NOT NULL");
        rejected(
            &mut db,
            "insert into t values (2,2,3,4)",
            "unique constraint",
        );
        rejected(&mut db, "update t set d=null", "NOT NULL");
        db.execute(
            "begin; insert into t values (2,2,null,4),(3,2,null,4);
                    insert into u values (1),(1); rollback",
        )
        .unwrap();
        assert_eq!(db.execute_one("select * from t").unwrap().rows.len(), 1);
    }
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
fn dense_integer_key_batches_check_existing_rows_and_fallback_atomically() {
    let mut db = Session::default();
    db.execute(
        "create table t(v int, k int primary key);
        insert into t values (0, 4), (0, -1);
        insert into t select 1, i from generate_series(0, 2) s(i);
        insert into t values (2, 2147483646), (2, 2147483647)",
    )
    .unwrap();
    let before = db.execute_one("select * from t").unwrap().rows;
    for (sql, reason) in [
        (
            "insert into t select 3, i from generate_series(3, 5) s(i)",
            "primary key",
        ),
        ("insert into t values (3, 2)", "primary key"),
        ("insert into t values (3, 5), (3, 6), (3, 5)", "primary key"),
        ("insert into t values (3, 5), (3, null)", "NOT NULL"),
    ] {
        rejected(&mut db, sql, reason);
        assert_eq!(before, db.execute_one("select * from t").unwrap().rows);
    }
    db.execute(
        "insert into t values (3, 5), (3, 8);
        update t set v=9 where 5=k",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select k from t where v=9").unwrap().rows,
        [vec![Value::Int(5)]]
    );
}

#[test]
fn column_checks_bind_the_complete_row_and_test_cast_values() {
    let mut db = Session::default();
    rejected(
        &mut db,
        "create table t(i int check(missing > 0))",
        "unknown column",
    );
    db.execute(
        "create table t(a int constraint ordered check(a < b) check(a), b int default 3);
        insert into t(a) values (1),(NULL),(-1);
        insert into t values (2,NULL)",
    )
    .unwrap();
    let before = db.execute_one("from t").unwrap().rows;
    assert_eq!(before.len(), 4);
    for sql in [
        "insert into t(a) values (1),(3)",
        "insert into t(a) select 0.1",
        "update t set a=a+1 returning *",
        "update t set b=1",
    ] {
        rejected(&mut db, sql, "CHECK");
        assert_eq!(db.execute_one("from t").unwrap().rows, before);
    }
    db.execute_one("update t set a=4, b=5").unwrap();
}

#[test]
fn numeric_checks_allow_unknown_and_nonzero_including_nonfinite_values() {
    let mut db = Session::default();
    db.execute(
        "create table t(f float check(1) check(f), d double check(d>0));
        insert into t values ('nan','inf'), ('-inf','nan'), (null,null);
        create table u(i int check(0))",
    )
    .unwrap();
    rejected(&mut db, "insert into u values (null)", "CHECK");
    rejected(&mut db, "insert into t values (0,1)", "CHECK");
    rejected(&mut db, "insert into t values (1,'-inf')", "CHECK");
    assert_eq!(db.execute_one("from t").unwrap().rows.len(), 3);
}

#[test]
fn checks_validate_conflict_results_and_each_update_from_match() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int primary key, j int check(j>0));
        insert into t values (1,2);
        insert into t values (1,0) on conflict do nothing;
        insert into t values (1,0) on conflict do update set j=3",
    )
    .unwrap();
    for sql in [
        "insert into t values (2,4),(1,1) on conflict do update set j=-1",
        "insert into t values (2,0) on conflict do nothing",
        "update t set j=v from (values(-1),(2)) s(v)",
    ] {
        rejected(&mut db, sql, "CHECK");
        assert_eq!(
            db.execute_one("from t").unwrap().rows,
            vec![vec![Value::Int(1), Value::Int(3)]]
        );
    }
}

#[test]
fn checks_survive_rename_restart_and_transactional_writes() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(i int check(t.i>0));
        insert into t values (1);
        alter table t rename column i to j;
        alter table t rename to u;
        begin; insert into u values (2)",
    )
    .unwrap();
    rejected(&mut db, "update u set j=0", "CHECK");
    db.execute_one("rollback").unwrap();
    db = db.restart().unwrap();
    rejected(&mut db, "insert into u values (-1)", "CHECK");
    assert_eq!(
        db.execute_one("from u").unwrap().rows,
        vec![vec![Value::Int(1)]]
    );
}

#[test]
fn check_evaluation_errors_roll_back_all_updated_rows() {
    let mut db = Session::default();
    db.execute("create table t(i int check(abs(i)>0)); insert into t values (1),(2)")
        .unwrap();
    rejected(&mut db, "update t set i=if(i=1,3,-2147483648)", "CHECK");
    assert_eq!(
        db.execute_one("from t").unwrap().rows,
        vec![vec![Value::Int(1)], vec![Value::Int(2)]]
    );
}

#[test]
fn malformed_check_prevents_earlier_batch_writes() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    assert!(
        db.execute("insert into t values(1); create table u(x int check(x >))")
            .is_err()
    );
    assert!(db.execute_one("from t").unwrap().rows.is_empty());
}

#[test]
fn exact_check_predicates_do_not_round_through_double() {
    let mut db = Session::default();
    db.execute(
        "create table t(x decimal(400,400) check(x), y decimal(400,0) check(y));
                create table u(b bignum check(b))",
    )
    .unwrap();
    let zeros = "0".repeat(399);
    db.execute_one(&format!("insert into t values ('0.{zeros}1','1{zeros}')"))
        .unwrap();
    rejected(&mut db, "update t set x=0", "CHECK");
    rejected(&mut db, "insert into u values (1)", "CHECK");
}

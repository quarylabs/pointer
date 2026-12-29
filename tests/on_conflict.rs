use pointer::{Session, Value::Int};

#[test]
fn only_accepted_rows_reserve_keys_after_casts_and_defaults() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int, b int default 7, c int unique, primary key(a,b));
         insert into t(a,c) values (1,10);
         insert into t(c,a) values (20,'01'), (10,'2'), (20,'2'),
             (30,'2'), (20,'3'), (30,'3') on conflict do nothing;
         insert into t select * from t on conflict do nothing;
         insert into t select 1,8,40 union all select 1,8,50 on conflict do nothing",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by all").unwrap().rows,
        [
            vec![Int(1), Int(7), Int(10)],
            vec![Int(1), Int(8), Int(40)],
            vec![Int(2), Int(7), Int(20)],
            vec![Int(3), Int(7), Int(30)],
        ]
    );
}

#[test]
fn null_components_exempt_only_their_own_unique_key() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int, b int, c int unique, unique(a,b));
         insert into t values (1,null,1), (2,3,null);
         insert into t values (1,null,2), (1,null,2), (1,null,null),
             (2,3,4), (null,3,4), (null,3,5), (3,3,6), (3,3,7)
             on conflict do nothing",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select c from t where c > 0 order by c")
            .unwrap()
            .rows,
        [
            vec![Int(1)],
            vec![Int(2)],
            vec![Int(4)],
            vec![Int(5)],
            vec![Int(6)]
        ]
    );
    assert_eq!(
        db.execute_one("select a from t where c is null order by a")
            .unwrap()
            .rows,
        [vec![Int(1)], vec![Int(2)]]
    );
}

#[test]
fn unrelated_errors_abort_the_entire_insert_even_on_conflicting_rows() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int primary key, b int unique, c int not null);
         insert into t values (1,1,1)",
    )
    .unwrap();
    for suffix in [
        "(1,3,null) on conflict do nothing",
        "(1,3,null) on conflict(a) do nothing",
        "(null,1,3) on conflict(b) do nothing",
        "(null,1,3) on conflict do nothing",
        "(1,3,'bad') on conflict do nothing",
        "(1,3,3) on conflict (c) do nothing",
        "(1,3,3) on conflict do update set c=4",
        "(1,3,3)",
    ] {
        let sql = format!("insert into t values (2,2,2), {suffix}");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
        assert_eq!(
            db.execute_one("select * from t").unwrap().rows,
            [vec![Int(1), Int(1), Int(1)]]
        );
    }
    db.execute_one("create table u(a int not null)").unwrap();
    assert!(
        db.execute_one("insert into u values (1) on conflict do nothing")
            .is_err()
    );
}

#[test]
fn update_binds_old_and_excluded_rows_and_evaluates_assignments_together() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, x int default 7, y int);
         insert into t values (1,2,3), (2,4,5), (3,6,7);
         insert into t as old(y,id) values (4,1), (1,2), (null,3), (0,4)
           on conflict do update set x = old.y + excluded.x, y = x
           where excluded.y > y;
         insert into t select 2,0,0 on conflict(id) do update set x=default",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by id").unwrap().rows,
        [
            vec![Int(1), Int(10), Int(2)],
            vec![Int(2), Int(7), Int(5)],
            vec![Int(3), Int(6), Int(7)],
            vec![Int(4), Int(7), Int(0)]
        ]
    );
}

#[test]
fn deduplicate_cast_keys_before_matching_and_leave_nulls_distinct() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int, b int, c int, unique(a,b));
         insert into t values (1,2,10);
         insert into t values ('01',2,3), ('1',2,9), ('1',3,4), ('1',3,5),
           ('1',null,6), ('1',null,7)
           on conflict(b,a) do update set c=t.c+excluded.c;
         insert into t values (1,2,0),(1,2,99)
           on conflict(a,b) do update set c=0 where excluded.c > 0;
         insert into t values (1,3,100) on conflict(a,b) do nothing",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select c from t order by c").unwrap().rows,
        [vec![Int(4)], vec![Int(6)], vec![Int(7)], vec![Int(13)]]
    );
}

#[test]
fn invalid_targets_and_assignments_fail_even_without_matches() {
    let mut db = Session::default();
    db.execute_one("create table t(a int, b int, c int unique, primary key(a,b))")
        .unwrap();
    for clause in [
        "do update set c=1",
        "(a) do update set c=1",
        "(a,a) do update set c=1",
        "(a,b,c) do update set c=1",
        "(missing) do nothing",
        "(a,b) do update set c=excluded.missing",
        "(c) do update set c=2,c=3",
        "(c) do update set a=1 where missing=1",
        "(c) where a=1 do nothing",
    ] {
        let sql = format!("insert into t values (1,2,3) on conflict {clause}");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
}

#[test]
fn late_failures_publish_neither_inserts_nor_updates() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int primary key, b int unique, c int not null);
        insert into t values (1,10,1),(2,20,2)",
    )
    .unwrap();
    let before = db.execute_one("select * from t").unwrap().rows;
    for action in [
        "b=excluded.b",
        "c=10//excluded.c",
        "c=null",
        "a=3",
        "c=2147483647+excluded.a",
    ] {
        let sql = format!(
            "insert into t values (3,30,3),(1,11,1),(2,30,0)
            on conflict(a) do update set {action}"
        );
        assert!(db.execute_one(&sql).is_err(), "{sql}");
        assert_eq!(db.execute_one("select * from t").unwrap().rows, before);
    }
    db.execute_one("insert into t values (1,10,4) on conflict(b) do update set a=excluded.c")
        .unwrap();
    assert_eq!(
        db.execute_one("select a from t order by a").unwrap().rows,
        [vec![Int(2)], vec![Int(4)]]
    );
}

#[test]
fn upsert_revisions_conflict_with_concurrent_updates() {
    let mut db = Session::default();
    db.execute("create table t(a int primary key,b int); insert into t values (1,1)")
        .unwrap();
    let mut other = db.connect();
    db.execute("begin; insert into t values (1,2),(2,3) on conflict do update set b=excluded.b")
        .unwrap();
    other.execute_one("update t set b=4").unwrap();
    assert!(db.execute_one("commit").is_err());
    assert_eq!(
        other.execute_one("select * from t").unwrap().rows,
        [vec![Int(1), Int(4)]]
    );
}

#[test]
fn conflict_conditions_keep_bare_names_bound_to_the_target_under_not_and_between() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, v int);
         insert into t values (1,2), (2,5);
         insert into t values (1,3), (2,4) on conflict(id)
           do update set v=v+excluded.v where not (v between excluded.v and 10)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select v from t order by v").unwrap().rows,
        [vec![Int(5)], vec![Int(5)]]
    );
}

#[test]
fn regex_and_or_keep_excluded_columns_qualified_only() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, label varchar);
         insert into t values (1,'old'), (2,'keep'), (3,'keep');
         insert into t values (1,'new'), (2,'force'), (3,'old')
           on conflict do update set label=excluded.label
           where regexp_matches(label,'^old') or excluded.label='force'",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select label from t order by label")
            .unwrap()
            .rows,
        ["force", "keep", "new"].map(|s| vec![pointer::Value::Text(s.into())])
    );
}

#[test]
fn returning_projects_only_applied_actions_and_errors_roll_back_the_batch() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, v int, label varchar);
                insert into t values (1,2,'old'),(2,4,'keep')",
    )
    .unwrap();
    let out = db
        .execute_one(
            "insert into t as dest values (1,3,'x'),(1,3,'x'),(2,5,'x'),(3,6,'x')
        on conflict(id) do update set v=v+excluded.v where label like 'o%'
        returning dest.id, v",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1), Int(5)], vec![Int(3), Int(6)]]);
    let before = db.execute_one("select * from t").unwrap().rows;
    assert!(
        db.execute_one(
            "insert into t values (1,7,'x'),(4,0,'x')
        on conflict do update set v=excluded.v returning 10//v"
        )
        .is_err()
    );
    assert_eq!(db.execute_one("select * from t").unwrap().rows, before);
}

#[test]
fn upsert_count_includes_only_applied_updates_and_inserts() {
    let mut db = Session::default();
    db.execute("create table t(id int primary key,v int); insert into t values (1,1),(2,2); begin")
        .unwrap();
    let out = db
        .execute_one(
            "insert into t values (1,3),(1,4),(2,0),(3,5)
        on conflict do update set v=excluded.v where excluded.v>0",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![pointer::Value::BigInt(2)]]);
    db.execute("rollback").unwrap();
    assert_eq!(
        db.execute_one("select * from t order by id").unwrap().rows,
        [vec![Int(1), Int(1)], vec![Int(2), Int(2)]]
    );
}

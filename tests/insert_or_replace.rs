use pointer::{Session, Value::*};

#[test]
fn omitted_columns_survive_matches_but_default_on_insert() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, x int default 8, y int);
                insert into t values (1,2,3)",
    )
    .unwrap();
    let out = db
        .execute_one("insert or replace into t as dst(y,id) values(5,2),(4,1) returning dst.id,x,y")
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Int(1), Int(2), Int(4)], vec![Int(2), Int(8), Int(5)]]
    );
    assert_eq!(
        db.execute_one("insert or replace into t(id) values(1) returning *")
            .unwrap()
            .rows,
        [vec![Int(1), Int(2), Int(4)]]
    );
}

#[test]
fn key_only_matches_count_and_duplicate_inputs_collapse() {
    let mut db = Session::default();
    db.execute_one("create table t(a int,b int,primary key(a,b))")
        .unwrap();
    for _ in 0..2 {
        let out = db
            .execute_one("insert or replace into t values(1,2),(1,2)")
            .unwrap();
        assert_eq!(out.rows, [vec![BigInt(1)]]);
    }
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(1), Int(2)]]
    );
}

#[test]
fn nullable_unique_keys_and_generated_columns_use_final_values() {
    let mut db = Session::default();
    db.execute(
        "create table g(z as(x+1),x int,y int unique);
                insert into g values(1,10)",
    )
    .unwrap();
    let out = db
        .execute_one("insert or replace into g select 2,10 returning *")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(3), Int(2), Int(10)]]);
    let out = db
        .execute_one("insert or replace into g values(4,'010'),(5,'10'),(6,null),(7,null)")
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(3)]]);
    assert_eq!(
        db.execute_one("select z from g order by z").unwrap().rows,
        [vec![Int(5)], vec![Int(7)], vec![Int(8)]]
    );
}

#[test]
fn generated_constraints_use_defaults_only_for_new_rows() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int primary key,x int default 2147483647,y int,g as (x+y));
         insert into t values(1,5,1)",
    )
    .unwrap();
    let out = db
        .execute_one("insert or replace into t(i,y) values(1,2) returning *")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1), Int(5), Int(2), Int(7)]]);
    assert!(
        db.execute_one("insert or replace into t(i,y) values(1,3),(2,3)")
            .is_err()
    );
    assert_eq!(db.execute_one("select * from t").unwrap().rows, out.rows);
}

#[test]
fn generated_checks_precede_both_returning_streams() {
    let mut db = Session::default();
    db.execute(
        "set threads=1;
         create table t(i int primary key, v int, g tinyint as (random()*200));
         select setseed(0)",
    )
    .unwrap();
    let out = db
        .execute_one("insert or replace into t values(1,0) returning random()")
        .unwrap();
    assert_eq!(out.rows, [vec![Real(0.5986428282519952)]]);
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.4803071930634627)]]
    );
    db.execute_one("select setseed(0.42)").unwrap();
    assert!(
        db.execute_one("insert or replace into t values(1,3) returning i")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select v from t").unwrap().rows,
        [vec![Int(0)]]
    );
}

#[test]
fn mixed_replacement_checks_generated_updates_before_inserts() {
    let mut db = Session::default();
    db.execute(
        "set threads=1;
         create table t(i int primary key,v int,g tinyint as (random()*200+v));
         select setseed(0);
         insert into t values(1,-60);
         select setseed(0)",
    )
    .unwrap();
    assert!(
        db.execute_one("insert or replace into t values(1,-40),(2,0) returning i")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select v from t").unwrap().rows,
        [vec![Int(-60)]]
    );
    db.execute_one("select setseed(0)").unwrap();
    let out = db
        .execute_one("insert or replace into t values(2,-185),(1,0) returning i")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1)], vec![Int(2)]]);
}

#[test]
fn replacement_returning_uses_separate_update_and_insert_streams() {
    let mut db = Session::default();
    db.execute(
        "set threads=1;
         create table t(i int primary key, v int, g as (random()));
         insert into t values(1,0);
         select setseed(0.42)",
    )
    .unwrap();
    let out = db
        .execute_one("insert or replace into t values(1,3),(2,4) returning *")
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(3), Real(0.18256470778688086)],
            vec![Int(2), Int(4), Real(0.7935885720545943)],
        ]
    );
}

#[test]
fn requires_one_key_and_rejects_explicit_conflict_actions() {
    let mut db = Session::default();
    db.execute(
        "create table a(i int); create table b(i int primary key,j int unique);
                create table c(i int unique)",
    )
    .unwrap();
    for suffix in [
        "a values(1)",
        "b values(1,2)",
        "c values(1) on conflict do nothing",
    ] {
        assert!(
            db.execute_one(&format!("insert or replace into {suffix}"))
                .is_err()
        );
    }
}

#[test]
fn failed_insert_or_projection_publishes_neither_action() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int primary key,x int not null);
                insert into t values (1,2)",
    )
    .unwrap();
    for suffix in ["(2,null)", "(2,2147483647) returning x+1"] {
        assert!(
            db.execute_one(&format!("insert or replace into t values(1,3),{suffix}"))
                .is_err()
        );
        assert_eq!(
            db.execute_one("select * from t").unwrap().rows,
            [vec![Int(1), Int(2)]]
        );
    }
}

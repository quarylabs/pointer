use pointer::{Session, Value::*};

fn count(db: &mut Session, sql: &str, n: i64) {
    let out = db.execute_one(sql).unwrap();
    assert_eq!(out.names, ["Count"]);
    assert_eq!(out.rows, [vec![BigInt(n)]]);
}

#[test]
fn first_action_per_pair_and_separate_unmatched_scopes() {
    let mut db = Session::default();
    db.execute("create table d(i int,v int); insert into d values (1,10),(2,20),(3,30)")
        .unwrap();
    count(
        &mut db,
        r#"merge into d as t using (values (1,11),(2,22),(4,44)) s(i,v)
        on t.i=s.i
        when matched and t.i=1 then update set "v"=s."v", i=t.v
        when matched and t.i=2 then do nothing
        when matched then error
        when not matched then insert (v,i) values (v,i)
        when not matched by source then update set v=v+1"#,
        3,
    );
    assert_eq!(
        db.execute_one("from d order by i").unwrap().rows,
        [
            vec![Int(2), Int(20)],
            vec![Int(3), Int(31)],
            vec![Int(4), Int(44)],
            vec![Int(10), Int(11)]
        ]
    );
    count(
        &mut db,
        "merge into d using d s using(i) when matched and false then error
        when not matched then insert when not matched by source then delete",
        0,
    );
}

#[test]
fn positional_writes_and_null_keys() {
    let mut db = Session::default();
    db.execute("create table d(i int,v int); insert into d values (1,1),(null,2)")
        .unwrap();
    count(
        &mut db,
        "merge into d using (values (1,10),(null,20)) s(i) using(i)
        when matched then update when not matched by source then delete
        when not matched by target then insert",
        3,
    );
    assert_eq!(
        db.execute_one("from d order by v").unwrap().rows,
        [vec![Int(1), Int(10)], vec![Null, Int(20)]]
    );
}

#[test]
fn bind_all_clauses_before_matching() {
    let mut db = Session::default();
    db.execute("create table d(i int,v int); create table s(i int,v int)")
        .unwrap();
    for clause in [
        "when matched then update set v=v",
        "when not matched then insert values (t.i,v)",
        "when not matched by source and s.i=0 then delete",
        "when matched then update set v=1,v=2",
        "when matched then update set i=d.i",
        "when matched then delete when matched then error",
        "when not matched then insert values (1)",
        "when matched then delete returning *",
    ] {
        let sql = format!("merge into d t using s on t.i=s.i {clause}");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
}

#[test]
fn late_failures_discard_updates_deletes_and_inserts() {
    let mut db = Session::default();
    db.execute(
        "create table d(i int primary key,v int unique); insert into d values (1,10),(2,20)",
    )
    .unwrap();
    let before = db.execute_one("from d order by i").unwrap().rows;
    for action in [
        "error",
        "insert values (10,30)",
        "insert values (i,10)",
        "insert values (null,30)",
        "insert values (i,'bad')",
    ] {
        let sql = format!(
            "merge into d using (values (1),(3),(4)) s(i) using(i)
            when matched then update set i=10
            when not matched by source then delete
            when not matched and i=3 then insert values (3,33)
            when not matched then {action}"
        );
        assert!(db.execute_one(&sql).is_err(), "{sql}");
        assert_eq!(db.execute_one("from d order by i").unwrap().rows, before);
    }
}

#[test]
fn rewrites_preserve_transaction_row_identity() {
    let mut db = Session::default();
    db.execute(
        "create table d(i int primary key,v int); insert into d values (1,10),(2,20);
        begin; insert into d values (3,30)",
    )
    .unwrap();
    count(
        &mut db,
        "merge into d using (select 3 as i union all select 1) s using(i)
        when matched then update set i=d.i+10",
        2,
    );
    db.execute("insert into d values (1,0),(3,0); commit")
        .unwrap();
    assert_eq!(
        db.execute_one("from d order by i").unwrap().rows,
        [
            vec![Int(1), Int(0)],
            vec![Int(2), Int(20)],
            vec![Int(3), Int(0)],
            vec![Int(11), Int(10)],
            vec![Int(13), Int(30)]
        ]
    );
}

#[test]
fn repeated_matches_count_pairs_but_conflicting_rewrites_fail() {
    let mut db = Session::default();
    db.execute("create table d(i int primary key,v int); insert into d values (1,10)")
        .unwrap();
    let prefix = "merge into d using (values (1,2),(1,3)) s(i,v) using(i)";
    count(
        &mut db,
        &format!("{prefix} when matched then update set v=d.v+s.v"),
        2,
    );
    assert!(
        db.execute_one(&format!(
            "{prefix} when matched and s.v=2 then update set i=2
        when matched then update set i=3"
        ))
        .unwrap_err()
        .contains("Conflict")
    );
    assert_eq!(
        db.execute_one("from d").unwrap().rows,
        [vec![Int(1), Int(13)]]
    );
    count(&mut db, &format!("{prefix} when matched then delete"), 2);
    assert!(db.execute_one("from d").unwrap().rows.is_empty());
}

#[test]
fn omitted_defaults_are_cast_before_key_validation() {
    let mut db = Session::default();
    db.execute(
        "create table p(i varchar primary key default 1, v int);
        insert into p values ('1',1)",
    )
    .unwrap();
    assert!(
        db.execute_one(
            "merge into p using (values (2)) s(v) on false
        when not matched then insert(v) values(v)"
        )
        .unwrap_err()
        .contains("primary key")
    );
    assert_eq!(
        db.execute_one("from p").unwrap().rows,
        [vec![Text("1".into()), Int(1)]]
    );
}

#[test]
fn explicit_default_does_not_capture_a_source_name() {
    let mut db = Session::default();
    db.execute("create table d(i int,v int default 42); insert into d values (1,0)")
        .unwrap();
    count(
        &mut db,
        r#"merge into d using (values (1,10),(2,20),(3,30)) s(i,"default") using(i)
        when matched then update set v=default
        when not matched and i=2 then insert values (i,default)
        when not matched then insert default values"#,
        3,
    );
    assert_eq!(
        db.execute_one("from d order by i nulls last").unwrap().rows,
        [
            vec![Int(1), Int(42)],
            vec![Int(2), Int(42)],
            vec![Null, Int(42)]
        ]
    );
}

#[test]
fn target_preserving_using_binds_the_target_key() {
    let mut db = Session::default();
    db.execute("create table d(i bigint,v varchar); insert into d values (1,null)")
        .unwrap();
    count(
        &mut db,
        "merge into d using (values (1)) s(i) using(i)
        when matched then update set v=typeof(i)
        when not matched by source then delete",
        1,
    );
    assert_eq!(
        db.execute_one("select v from d").unwrap().rows,
        [vec![Text("BIGINT".into())]]
    );
}

#[test]
fn explicit_positional_actions_use_source_order() {
    for (update, insert) in [("set *", "*"), ("by position", "by position")] {
        let mut db = Session::default();
        db.execute("create table d(i int,v int); insert into d values (1,0)")
            .unwrap();
        count(
            &mut db,
            &format!(
                "merge into d using (values (1,10),(2,20)) s(v,i) on d.i=s.v
            when matched then update {update}
            when not matched then insert {insert}"
            ),
            2,
        );
        assert_eq!(
            db.execute_one("from d order by i").unwrap().rows,
            [vec![Int(1), Int(10)], vec![Int(2), Int(20)]]
        );
    }
}

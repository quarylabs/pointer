use pointer::{Session, Value::Int};

fn rejected(db: &mut Session, sql: &str) {
    let error = db.execute_one(sql).unwrap_err().to_string();
    assert!(error.contains("foreign key constraint"), "{sql}: {error}");
}

fn ids(db: &mut Session, table: &str, expected: &[i32]) {
    assert_eq!(
        db.execute_one(&format!("select id from {table} order by id"))
            .unwrap()
            .rows,
        expected.iter().map(|&i| vec![Int(i)]).collect::<Vec<_>>()
    );
}

fn setup(db: &mut Session) {
    db.execute(
        "create table P(Id int primary key);
                create table C(id int references p(ID));
                insert into p values (1),(2),(3)",
    )
    .unwrap();
}

#[test]
fn writes_are_atomic_on_both_sides() {
    let mut db = Session::default();
    setup(&mut db);
    db.execute("insert into c values (1),(2)").unwrap();
    rejected(&mut db, "insert into c values (3),(4) returning *");
    rejected(&mut db, "update c set id=id+2 returning *");
    rejected(&mut db, "update p set id=id+10");
    rejected(&mut db, "delete from p where id>1 returning *");
    ids(&mut db, "c", &[1, 2]);
    ids(&mut db, "p", &[1, 2, 3]);
    db.execute("update c set id=3 where id=2; delete from p where id=2")
        .unwrap();
    rejected(&mut db, "insert into c values (2)");
    db.execute("delete from c where id=1; update p set id=2 where id=1; insert into c values (2)")
        .unwrap();
    ids(&mut db, "c", &[2, 3]);
}

#[test]
fn rollback_restart_and_dependency_lifetime() {
    let mut db = Session::default().load_temporary().unwrap();
    setup(&mut db);
    db.execute(
        "alter table p add column v int default 5;
                insert into c values (1);
                begin; delete from c; rollback;
                begin; insert into p(id) values (4); insert into c values (4); rollback",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    rejected(&mut db, "insert into c values (4)");
    rejected(&mut db, "delete from p");
    for sql in [
        "drop table p",
        "alter table p rename to q",
        "alter table p rename column id to x",
        "alter table c drop column id",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    db.execute("begin; drop table c; drop table p; rollback")
        .unwrap();
    rejected(&mut db, "delete from p");
    db.execute("drop table c; drop table p").unwrap();
}

#[test]
fn concurrent_commits_cannot_orphan_rows_or_retarget_a_new_constraint() {
    let mut db = Session::default();
    setup(&mut db);
    let mut other = db.connect();
    db.execute("begin; insert into c values (1)").unwrap();
    other.execute_one("delete from p where id=1").unwrap();
    rejected(&mut db, "commit");
    ids(&mut db, "c", &[]);
    db.execute("begin; delete from p").unwrap();
    other.execute_one("insert into c values (2)").unwrap();
    rejected(&mut db, "commit");
    ids(&mut db, "p", &[2, 3]);
    db.execute("drop table c; begin; create table fresh(id int references p)")
        .unwrap();
    other
        .execute("drop table p; create table p(id int primary key)")
        .unwrap();
    assert!(db.execute_one("commit").is_err());
    assert!(db.execute_one("select * from fresh").is_err());
}

#[test]
fn unique_composite_keys_nulls_and_conflicts() {
    let mut db = Session::default();
    db.execute("create table p(a int, b varchar, unique(a,b));
        create table c(id int primary key,x int,y varchar,constraint fk foreign key(x,y) references P(A,B));
        insert into p values (1,'x'),(2,'y');
        insert into c values (1,1,'x'),(2,null,'z'),(3,9,null),(4,1,'x')").unwrap();
    rejected(&mut db, "insert into c values (5,1,'y')");
    rejected(
        &mut db,
        "insert into c values (1,2,'x') on conflict(id) do update set x=excluded.x",
    );
    rejected(&mut db, "delete from p where a=1");
    db.execute_one("delete from p where a=2").unwrap();
}

#[test]
fn self_references_use_existing_parents() {
    let mut db = Session::default();
    db.execute_one("create table c(id int primary key, j int references C)")
        .unwrap();
    rejected(&mut db, "insert into c values (1,null),(2,1)");
    db.execute("insert into c values (1,null); insert into c values (2,1)")
        .unwrap();
    rejected(&mut db, "delete from c");
    rejected(&mut db, "update c set j=9");
    rejected(&mut db, "update c set j=2 where id=2");
    ids(&mut db, "c", &[1, 2]);
    db.execute("delete from c where id=2; delete from c")
        .unwrap();
}

#[test]
fn invalid_declarations_do_not_publish_a_table() {
    let mut db = Session::default();
    db.execute_one("create table p(id int primary key, x int)")
        .unwrap();
    for def in [
        "x int references missing",
        "x int references p(missing)",
        "x int references p(x)",
        "x varchar references p(id)",
        "x int references p(id) on delete cascade",
        "x int, foreign key (x,x) references p(id)",
        "x int, foreign key (y) references p(id)",
    ] {
        assert!(
            db.execute_one(&format!("create table c({def})")).is_err(),
            "{def}"
        );
    }
    db.execute_one("create table c(x int references p)")
        .unwrap();
    assert!(
        db.execute_one("alter table p rename column id to v")
            .is_err()
    );
}

#[test]
fn committed_and_transaction_local_references_have_distinct_lifetimes() {
    let mut db = Session::default();
    setup(&mut db);
    db.execute("insert into c values (1); begin; delete from c")
        .unwrap();
    rejected(&mut db, "delete from p where id=1");
    db.execute(
        "rollback; begin; insert into c values (2); delete from c where id=2;
                delete from p where id=2; commit",
    )
    .unwrap();
    ids(&mut db, "p", &[1, 3]);
    ids(&mut db, "c", &[1]);
    rejected(&mut db, "insert into c values (2)");
}

#[test]
fn concurrent_column_name_reuse_cannot_retarget_a_reference() {
    for create_first in [true, false] {
        let mut creator = Session::default();
        creator
            .execute("create table p(id int primary key, alt int unique)")
            .unwrap();
        let mut editor = creator.connect();
        creator
            .execute("begin; create table c(k int references p(id))")
            .unwrap();
        editor.execute("begin; alter table p rename column id to old_id; alter table p rename column alt to id").unwrap();
        let (first, second) = if create_first {
            (&mut creator, &mut editor)
        } else {
            (&mut editor, &mut creator)
        };
        first.execute_one("commit").unwrap();
        assert!(second.execute_one("commit").is_err());
    }
}

#[test]
fn computed_inserts_validate_the_entire_batch_before_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table s as select i from range(3) r(i);
         create table p(id bigint primary key);
         create table c(id bigint references p, v varchar);
         insert into p values (0),(1)",
    )
    .unwrap();
    let insert = "insert into c select i, concat('n', i) from s";
    rejected(&mut db, insert);
    assert!(db.execute_one("select * from c").unwrap().rows.is_empty());
    db.execute_one("insert into p values (2)").unwrap();
    db.execute_one(insert).unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(db.execute_one("select * from c").unwrap().rows.len(), 3);
    rejected(&mut db, "delete from p where id=2");
}

#[test]
fn replacement_respects_parent_dependencies_and_releases_child_keys() {
    let mut db = Session::default();
    setup(&mut db);
    db.execute_one("insert into c values (1)").unwrap();
    for sql in [
        "create or replace table P(id int primary key)",
        "create or replace table P as select * from p",
        "drop table p cascade",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
        ids(&mut db, "p", &[1, 2, 3]);
        rejected(&mut db, "delete from p");
    }
    db.execute("create or replace table c(id int references p); delete from p")
        .unwrap();
    rejected(&mut db, "insert into c values (1)");
    db.execute("create or replace table c as select * from c; drop table p")
        .unwrap();
}

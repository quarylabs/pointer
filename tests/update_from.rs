use pointer::{Session, Value::Int};

fn setup() -> Session {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, v int not null);
                insert into t values (1,10),(2,20),(3,30)",
    )
    .unwrap();
    db
}

#[test]
fn self_join_sees_only_original_rows() {
    let mut db = setup();
    db.execute_one("update t as dst set v=prev.v from t prev where dst.id=prev.id+1")
        .unwrap();
    assert_eq!(
        db.execute_one("select v from (select id,v from t order by id) sorted_rows")
            .unwrap()
            .rows,
        [vec![Int(10)], vec![Int(10)], vec![Int(20)]]
    );
}

#[test]
fn joined_and_derived_sources_share_the_select_scope() {
    let mut db = setup();
    db.execute(
        "create table src(k int, n int);
        insert into src values (1,7),(NULL,9);
        update t dst set v=dst.v+s.x+extra.i
        from (select k,n+1 as x from src) s join src b on b.k=s.k,
             range(1,2) as extra(i)
        where dst.id=b.k;
        update t set v=9 from (select k from src where k=42) empty_src",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select v from (select id,v from t order by id) sorted_rows")
            .unwrap()
            .rows,
        [vec![Int(19)], vec![Int(20)], vec![Int(30)]]
    );
}

#[test]
fn duplicate_matches_choose_one_complete_assignment_without_accumulating() {
    let mut db = setup();
    db.execute_one(
        "update t set id=t.id+s.a,v=t.id+t.v+s.b
        from (values (3,50),(6,80)) s(a,b) where t.id=1",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by id").unwrap().rows,
        [
            vec![Int(2), Int(20)],
            vec![Int(3), Int(30)],
            vec![Int(7), Int(91)]
        ]
    );
}

#[test]
fn all_matches_are_checked_before_publishing() {
    let mut db = setup();
    for sql in [
        "update t set v=s.n from (values (1,'9'),(2,'bad'),(2,'8')) s(k,n) where t.id=s.k",
        "update t set v=s.n from (values (1,9),(2,NULL),(2,8)) s(k,n) where t.id=s.k",
        "update t set id=s.k,v=99 from (values (4),(5)) s(k)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
        assert_eq!(
            db.execute_one("select * from t order by id").unwrap().rows,
            [
                vec![Int(1), Int(10)],
                vec![Int(2), Int(20)],
                vec![Int(3), Int(30)]
            ]
        );
    }
}

#[test]
fn binding_errors_do_not_depend_on_matching_rows() {
    let mut db = setup();
    db.execute_one("create table src(id int)").unwrap();
    for sql in [
        "update t set v=id from src",
        "update t a set v=t.id from src",
        "update t set v=src.id from src s",
        "update t set v=0 from t",
        "update t set v=0 from src s, src s",
        "update t set v=1,v=2 from src",
        "update t set v=1 from src where id=0",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn transaction_reads_its_pending_source_and_can_roll_back() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1);
                begin; insert into t values (2);
                update t d set i=d.i+s.i from t s where s.i=2",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by i").unwrap().rows,
        [vec![Int(3)], vec![Int(4)]]
    );
    db.execute_one("rollback").unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(1)]]
    );
}

#[test]
fn target_counts_towards_product_limit() {
    let mut db = Session::default();
    db.execute_one("create table t as select range as i from range(1001)")
        .unwrap();
    let err = db
        .execute_one("update t set i=1 from range(1000) s")
        .unwrap_err();
    assert!(err.to_string().contains("cross product limit"));
}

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
        "(null,1,3) on conflict do nothing",
        "(1,3,'bad') on conflict do nothing",
        "(1,3,3) on conflict (a) do nothing",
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

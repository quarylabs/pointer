use pointer::{Session, Value::*};

#[test]
fn each_star_matches_its_own_inputs() {
    let mut db = Session::default();
    db.execute("create table t(i int, j int, k int); insert into t values (1,2,3)")
        .unwrap();
    let out = db
        .execute_one(
            r#"select * exclude ("I", l.j, r.k), l.* exclude 'j', r.* exclude (i,j,k)
           from t l, t r"#,
        )
        .unwrap();
    assert_eq!(out.names, ["k", "j", "i", "k"]);
    assert_eq!(out.rows, [vec![Int(3), Int(2), Int(1), Int(3)]]);
    db.execute_one("create table copy_t as select * exclude (j,) from t")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from copy_t").unwrap().names,
        ["i", "k"]
    );
}

#[test]
fn validate_even_without_rows() {
    let mut db = Session::default();
    db.execute_one("create table t(i int, j int)").unwrap();
    for sql in [
        "select * exclude (i,j) from t",
        "select * exclude (i,I) from t",
        "select * exclude (t.i,i) from t",
        "select * exclude (i,t.i) from t",
        "select * exclude (l.i,l.i) from t l",
        "select l.* exclude r.i from t l, t r",
        "select * exclude (l.i,r.i) from t l",
        "select * exclude missing from t",
        "select missing.* exclude i, 1 from t",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select * exclude (i,j), 42 as x from t")
            .unwrap()
            .names,
        ["x"]
    );
}

#[test]
fn using_moves_the_merged_key_but_keeps_qualified_slots() {
    let mut db = Session::default();
    let from = "from (values (1,2),(2,4)) l(i,a) full join (values (1,3),(3,6)) r(i,b) using(i)";
    let out = db
        .execute_one(&format!(
            "select * exclude l.i, l.* exclude a, r.* exclude b {from} order by 2"
        ))
        .unwrap();
    assert_eq!(out.names, ["a", "i", "b", "i", "i"]);
    assert_eq!(
        out.rows,
        [
            vec![Int(2), Int(1), Int(3), Int(1), Int(1)],
            vec![Int(4), Int(2), Null, Int(2), Null],
            vec![Null, Int(3), Int(6), Null, Int(3)],
        ]
    );
    let out = db
        .execute_one(&format!("select * exclude r.i {from} order by 1"))
        .unwrap();
    assert_eq!(out.names, ["i", "a", "b"]);
    assert_eq!(out.rows[2], [Int(3), Null, Int(6)]);
}

#[test]
fn exclude_members_before_deduplicating_using_groups() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select * exclude (l.i, r.i) from (values (1,2,3)) l(i,j,k)
        join (values (1,4,5)) r(i,j,k) using(i)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(2), Int(3), Int(4), Int(5)]]);
    let out = db
        .execute_one(
            "select * exclude (l.i, r.i) from (values (1,2)) l(i,a)
        join (values (1,3)) r(i,b) using(i) right join (values (4,5)) s(i,c) using(i)",
        )
        .unwrap();
    assert_eq!(out.names, ["a", "b", "i", "c"]);
    assert_eq!(out.rows, [vec![Null, Null, Int(4), Int(5)]]);
}

#[test]
fn excluded_spelling_does_not_leak_into_ctas() {
    let mut db = Session::default();
    db.execute(
        r#"create table t("Rank" int, "Keep" int);
        create table u as select t.* exclude t.rank, row_number() over () as rank from t"#,
    )
    .unwrap();
    let rows = db.execute_one("describe u").unwrap().rows;
    assert_eq!(rows[0][0], Text("Keep".into()));
    assert_eq!(rows[1][0], Text("rank".into()));
}

#[test]
fn empty_star_shifts_an_exists_order_key_left() {
    let mut db = Session::default();
    let err = db
        .execute_one(
            "select exists(select * exclude i, (select 1 union all select 2)
        from (select 1 i) t order by 1)",
        )
        .unwrap_err();
    assert!(err.to_string().contains("More than one row"));
}

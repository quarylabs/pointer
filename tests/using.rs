use pointer::{Session, Value::*};

#[test]
fn using_matches_all_keys_and_keeps_left_order() {
    let out = Session::default()
        .execute_one(
            r#"select * from (values (9,1,2),(8,null,2)) a(v,x,y)
           join (values (2,1,5),(2,1,5),(3,1,6),(2,null,7)) b(y,x,w)
           using (y,"X",x)"#,
        )
        .unwrap();
    assert_eq!(out.names, ["v", "x", "y", "w"]);
    assert_eq!(
        out.rows,
        [
            vec![Int(9), Int(1), Int(2), Int(5)],
            vec![Int(9), Int(1), Int(2), Int(5)]
        ]
    );
}

#[test]
fn full_join_coalesces_only_the_unqualified_key() {
    let out = Session::default()
        .execute_one(
            "select *, a.*, b.k from (values (1),(2),(null)) a(k)
         full outer join (values (2),(3),(null)) b(k) using(k) order by 1",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(1), Null],
            vec![Int(2), Int(2), Int(2)],
            vec![Int(3), Null, Int(3)],
            vec![Null, Null, Null],
            vec![Null, Null, Null],
        ]
    );
}

#[test]
fn chained_joins_match_previously_merged_slots() {
    let out = Session::default()
        .execute_one(
            "select k, a.k, b.k, c.k, d.v from (values (1)) a(k)
         full join (values (2)) b(k) using(k)
         right join (values (2),(3)) c(k) using(k)
         join (values (2,8),(3,9)) d(k,v) using(k)
         join (values (3)) e(z) on k=e.z where k=3",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(3), Null, Null, Int(3), Int(9)]]);
}

#[test]
fn comma_chain_offsets_and_grouping_use_merged_columns() {
    let out = Session::default()
        .execute_one(
            "select k, count(b.k) from (values (9)) d(z),
         (values (1)) a(k) full join (values (2),(2)) b(k) using(k)
         group by k order by 1",
        )
        .unwrap();
    assert_eq!(out.rows.len(), 2);
    assert_eq!(out.rows[0][0], Int(1));
    assert_eq!(out.rows[1][0], Int(2));
    assert_eq!(out.rows[1][1].to_string(), "2");
}

#[test]
fn left_semi_and_anti_preserve_left_keys() {
    let mut db = Session::default();
    for (kind, expected) in [
        ("left", vec![vec![Int(1)], vec![Int(1)], vec![Null]]),
        ("semi", vec![vec![Int(1)]]),
        ("anti", vec![vec![Null]]),
    ] {
        let sql = format!(
            "select * from (values (1),(null)) a(k) {kind} join (values (1),(1),(null)) b(k) using(k)"
        );
        assert_eq!(db.execute_one(&sql).unwrap().rows, expected);
    }
}

#[test]
fn derived_names_are_unique_per_input_not_across_the_join() {
    let mut db = Session::default();
    let inputs = "from (select 1 hello, 2 HeLlO) a join (select 1 hello, 3 hello) b";
    let out = db
        .execute_one(&format!("select * {inputs} using (hello)"))
        .unwrap();
    assert_eq!(out.names, ["hello", "hello_1", "hello_1"]);
    assert_eq!(out.rows, [vec![Int(1), Int(2), Int(3)]]);
    assert_eq!(
        db.execute_one(&format!("select hello_1 {inputs} using (hello)"))
            .unwrap_err(),
        "ambiguous column hello_1"
    );
    assert!(
        db.execute_one(&format!("select * {inputs} using (hello, hello_1)"))
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn derived_aliases_precede_case_insensitive_suffix_assignment() {
    let mut db = Session::default();
    let out = db
        .execute_one("select x, x_1, x_2, x_1_1 from (values (1,2,3,4)) t(x,X,x_1,X)")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1), Int(2), Int(4), Int(3)]]);
    let out = db
        .execute_one("select y, x from (select 1 x, 2 X) t(y)")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1), Int(2)]]);
}

#[test]
fn rejects_missing_ambiguous_and_invalid_keys_even_without_rows() {
    let mut db = Session::default();
    db.execute("create table a(k int,v int); create table b(k int,w int)")
        .unwrap();
    for sql in [
        "select a.* from a join a using(k)",
        "select t.* from a t join b t using(k)",
        "select * from a join b using(v)",
        "select * from a join b using(w)",
        "select * from a cross join b join a c using(k)",
        "select * from a join b using(k) join a c using(v) where k=1",
        "select * from a join b using()",
        "select * from a join b using(a.k)",
        "select * from a join b using(k+1)",
        "select * from a cross join b using(k)",
        "select b.k from a semi join b using(k)",
        "select k from a join b on a.k=b.k",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn update_from_offsets_merged_and_qualified_join_keys() {
    let mut db = Session::default();
    db.execute(
        "create table dst(id int, v int);
                insert into dst values (1,0),(2,0);
                update dst set v=k+b.k
                from (values (1)) a(k) full join (values (2)) b(k) using(k)
                where dst.id=k and a.k is null",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select v from dst order by v").unwrap().rows,
        [vec![Int(0)], vec![Int(4)]]
    );
}

#[test]
fn qualify_alias_follows_the_full_join_coalesced_slot() {
    let out = Session::default()
        .execute_one(
            "select k, row_number() over (order by k) as rn
             from (values (1)) a(k) full join (values (2)) b(k) using(k)
             qualify rn=2",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(2), Int(2)]]);
}

#[test]
fn generated_names_are_bound_before_discarding_derived_values() {
    let mut db = Session::default();
    let rank = db
        .execute_one("select row_number() over () as x_1 from (select 0 x, 1 X) t qualify x_1 = 1")
        .unwrap();
    assert_eq!(rank.rows, [vec![Int(1)]]);
    for source in ["(select 0 x, 1 X, 0 x_1) t", "(values (0,1,0)) t(x,X,x_1)"] {
        let sql = format!("select (select 42) from {source} where x_1=1");
        assert_eq!(db.execute_one(&sql).unwrap().rows, [vec![Int(42)]]);
    }
}

#[test]
fn pruning_distinguishes_expansions_from_unaliased_columns() {
    let mut db = Session::default();
    let out = db.execute_one(
        "select (select 42) from (select columns(*) as x, 0 x from (select 0 a, 1 b)) t where x_1=1"
    ).unwrap();
    assert_eq!(out.rows, [vec![Int(42)]]);
    let out = db
        .execute_one(
            "select row_number() over (order by bad) as rn
         from (select 0 rn, cast('a' as integer) bad, v from (select 1 v)) t qualify rn=1",
        )
        .unwrap();
    assert!(out.rows.is_empty());
}

use pointer::{Session, Value::*};

#[test]
fn grouped_input_precedes_alias_but_ungrouped_input_does_not() {
    let mut db = Session::default();
    let results = db
        .execute(
            "select a as b, sum(a) as a from (values (42),(84),(42)) t(a)
         group by b having a=42;
         select b, sum(a) as a from (values (1,0),(1,1)) t(a,b)
         group by b having a>0 order by all;
         select a+1 as a from (values (42),(84)) t(a) group by a having a=42;
         select a, sum(b) as x, max(b) as x from (values (1,2),(1,2)) t(a,b)
         group by a having x=2;",
        )
        .unwrap();
    assert_eq!(results[0].rows, [vec![Int(42), HugeInt(84)]]);
    assert_eq!(
        results[1].rows,
        [vec![Int(0), HugeInt(1)], vec![Int(1), HugeInt(1)]]
    );
    assert_eq!(results[2].rows, [vec![Int(43)]]);
    assert_eq!(results[3].rows, [vec![Int(1), HugeInt(4), Int(2)]]);
}

#[test]
fn quoted_group_keys_and_unknown_predicates() {
    let mut db = Session::default();
    let results = db
        .execute(
            r#"select a as "User" from (values (null),(1),(2)) t(a)
           group by "user" having "USER"<>2;
           select a+1 as "New Key", count(*) as n from (values (1),(1),(2)) t(a)
           group by "New Key" having "new key"=2 and n=2;
           select a from (values (1),(2)) t(a) group by a having null;
           select a from (values (null),(1)) t(a) group by a having a is null;"#,
        )
        .unwrap();
    assert_eq!(results[0].rows, [vec![Int(1)]]);
    assert_eq!(results[1].rows, [vec![Int(2), BigInt(2)]]);
    assert!(results[2].rows.is_empty());
    assert_eq!(results[3].rows, [vec![Null]]);
}

#[test]
fn filter_finalized_groups_before_projection_and_ordering() {
    let mut db = Session::default();
    let results = db
        .execute(
            "create table t(k int, v int);
         insert into t values (1,2),(1,4),(2,null),(null,5);
         select k, avg(v) as m from t group by k having m=3 and avg(v)=3;
         select count(*) from t group by k having t.k=1 and count(distinct v)=2;
         select k, sum(v) as s from t group by k having s>0 order by all;
         select * from (select k from t group by k having sum(v) is null) q
         union all select 9 order by all;
         select cast(a as int) from (values ('1'),('x')) t(a) group by a having a='1';
         select k from t group by k having count(*) in
             (select count(*) from (values (1),(1)) z(a) group by a having max(a)=1);",
        )
        .unwrap();
    assert_eq!(results[2].rows, [vec![Int(1), Real(3.0)]]);
    assert_eq!(results[3].rows, [vec![BigInt(2)]]);
    assert_eq!(
        results[4].rows,
        [vec![Int(1), HugeInt(6)], vec![Null, HugeInt(5)]]
    );
    assert_eq!(results[5].rows, [vec![Int(2)], vec![Int(9)]]);
    assert_eq!(results[6].rows, [vec![Int(1)]]);
    assert_eq!(results[7].rows, [vec![Int(1)]]);
}

#[test]
fn reject_invalid_references_even_on_empty_input() {
    let mut db = Session::default();
    db.execute_one("create table t(k int, v int)").unwrap();
    for predicate in [
        "v>1",
        "t.n=2",
        "sum(max(v))>1",
        "sum(missing)=0",
        "row_number() over ()=1",
        "getvariable(count(*))=1",
    ] {
        let sql = format!("select k, count(*) as n from t group by k having {predicate}");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
    assert!(
        db.execute_one("select t.k from t, t u group by t.k having k=1")
            .is_err()
    );
}

#[test]
fn guards_short_circuit_scalar_aliases_after_aggregation() {
    let result = Session::default()
        .execute_one(
            "select cast(a as int) as n from (values ('1'),('x')) t(a)
         group by a having count(*) = 1 and a <> 'x' and n=1",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(1)]]);
}

#[test]
fn group_by_all_adds_only_referenced_inputs() {
    let mut db = Session::default();
    let results = db.execute(
        "select * from (select 1) t0(c0) group by c0 having c0>0;
         select c0 from (select 1) t0(c0) group by all having c0>0;
         select c0 from (select 1,1 union all select 1,2) t0(c0,c1) group by all order by c0;
         select c0 from (select 1,1 union all select 1,2) t0(c0,c1) group by all having c1>0 order by c0;
         select distinct a from (values (1,1),(1,2)) t(a,b) group by all having b>0;"
    ).unwrap();
    for result in &results[..3] {
        assert_eq!(result.rows, [vec![Int(1)]]);
    }
    assert_eq!(results[3].names, ["c0"]);
    assert_eq!(results[3].rows, [vec![Int(1)], vec![Int(1)]]);
    assert_eq!(results[4].rows, [vec![Int(1)]]);
}

#[test]
fn group_by_all_keeps_hidden_keys_separate_from_aggregate_arguments() {
    let mut db = Session::default();
    let results = db
        .execute(
            "select a, count(*) as n from
            (values (1,1,5,1),(1,1,7,1),(1,2,9,1),(1,2,10,2),(1,2,11,null)) t(a,b,v,c)
         group by all having t.c>0 and b in (1,2) and sum(v)>=9 and n>0 order by all;
         select a as b, count(*) from (values (1,2),(1,3)) t(a,b) group by all having b=1;
         select a%2 as k, count(*) from (values (1),(3),(4)) t(a) group by all having k=1;
         select count(*) from range(0) group by all having count(*)=0;
         select count(*) from range(3) t(x) group by all having x>0;
         select * from (values (1,2),(1,2),(1,null)) t(a,b) group by all order by all;",
        )
        .unwrap();
    assert_eq!(
        results[0].rows,
        [
            vec![Int(1), BigInt(1)],
            vec![Int(1), BigInt(1)],
            vec![Int(1), BigInt(2)]
        ]
    );
    for result in &results[1..3] {
        assert_eq!(result.rows, [vec![Int(1), BigInt(2)]]);
    }
    assert_eq!(results[3].rows, [vec![BigInt(0)]]);
    assert_eq!(results[4].rows, [vec![BigInt(1)], vec![BigInt(1)]]);
    assert_eq!(results[5].rows, [vec![Int(1), Int(2)], vec![Int(1), Null]]);
    for sql in [
        "select a from (values (1,2)) t(a,b) group by a having b>0",
        "select a from (values (1,2)) t(a,b) group by all having missing>0",
        "select a%2 from (values (1),(3)) t(a) group by all having a%2=1",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
}

#[test]
fn group_by_all_widens_keyless_min_before_having() {
    let result = Session::default()
        .execute_one(
            "select count(*) from (values (3),(4::double)) t(x)
         group by all having min(x)//2=1.5",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![BigInt(2)]]);
}

#[test]
fn exists_keeps_having_inputs_but_skips_unused_outputs() {
    let results = Session::default()
        .execute(
            "select exists(select count(*) as n from (values(1),(1)) t(a) group by a having n=2);
         select exists(select 1 from (values(1),(1)) t(a) group by a having a=1 and count(*)=1);
         select exists(select (select 2) as x from (values(1)) t(a) group by a having x=2);
         select exists(select cast(a as int) from (values('x')) t(a) group by a having count(*)=1);
         select a from (values(1),(1)) t(a) group by a having count(*)=(select 2);",
        )
        .unwrap();
    assert_eq!(results[0].rows, [vec![Bool(true)]]);
    assert_eq!(results[1].rows, [vec![Bool(false)]]);
    assert_eq!(results[2].rows, [vec![Bool(true)]]);
    assert_eq!(results[3].rows, [vec![Bool(true)]]);
    assert_eq!(results[4].rows, [vec![Int(1)]]);
}

#[test]
fn exists_preserves_implicit_keys_and_having_aliases() {
    let results = Session::default().execute(
        "select exists(select a, count(*) as n from (values(1),(2)) t(a) group by all having n=2);
         select exists(select count(*) as n from (values(1),(1)) t(a) group by all having a=1 and n=2);
         select exists(select count(*) from range(3) group by all having false);
         select exists(select a+(select 1) as k from (values(1)) t(a) group by all having k=2);"
    ).unwrap();
    assert_eq!(results[0].rows, [vec![Bool(false)]]);
    assert_eq!(results[1].rows, [vec![Bool(true)]]);
    assert_eq!(results[2].rows, [vec![Bool(false)]]);
    assert_eq!(results[3].rows, [vec![Bool(true)]]);
}

#[test]
fn keyless_all_keeps_scalar_values_after_empty_filter() {
    let results = Session::default()
        .execute(
            "select (select 7) as x, count(*) from range(2) where false group by all having x=7;
         select (select 7) as x from range(2) where false group by all having true;",
        )
        .unwrap();
    assert_eq!(results[0].rows, [vec![Int(7), BigInt(0)]]);
    assert_eq!(results[1].rows, [vec![Int(7)]]);
}

#[test]
fn exists_skips_scalar_only_projections_under_all() {
    let result = Session::default().execute_one(
        "select exists(select (select x from range(2) t(x)), count(*) from range(2) group by all)"
    ).unwrap();
    assert_eq!(result.rows, [vec![Bool(true)]]);
}

#[test]
fn rejected_rows_skip_implicit_keys_and_aggregate_arguments() {
    let results = Session::default().execute(
        "select a+(select x from range(2) t(x)), count(*) from range(2) t(a) where false group by all;
         select sum((select x from range(2) t(x))) as s from range(2) where false group by all having s is null;"
    ).unwrap();
    assert!(results[0].rows.is_empty());
    assert_eq!(results[1].rows, [vec![Null]]);
}

#[test]
fn keyless_all_is_not_an_empty_derived_source() {
    let result = Session::default()
        .execute_one(
            "select sum((select 7)) from
         (select count(*) from range(2) where false group by all) t group by all",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![HugeInt(7)]]);
}

#[test]
fn having_reuses_a_volatile_group_key_but_not_a_volatile_projection() {
    let mut db = Session::default();
    let result = db
        .execute_one("select random() as k from (values (1)) t(i) group by k having k=k")
        .unwrap();
    assert!(matches!(result.rows.as_slice(), [row] if matches!(row.as_slice(), [Real(_)])));
    assert!(
        db.execute_one("select random() as k from (values (1)) t(i) group by i having k=k")
            .is_err()
    );
}

#[test]
fn rejected_implicit_groups_do_not_reset_the_seed() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.1)").unwrap();
    let expected = db.execute_one("select random()").unwrap();
    db.execute("select setseed(0.1); select setseed(0.2) group by all having false")
        .unwrap();
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        expected.rows
    );
}

#[test]
fn skipped_table_does_not_reserve_implicit_having_streams() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.1)").unwrap();
    let expected = db.execute_one("select random()").unwrap();
    db.execute(
        "select setseed(0.1); create table t(i int);
        create table if not exists t as select 1 as i group by all having random()>0",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        expected.rows
    );
}

#[test]
fn implicit_keys_reserve_random_streams_before_outputs() {
    let mut db = Session::default();
    for having in ["", " having true"] {
        db.execute_one("select setseed(0.1)").unwrap();
        let result = db
            .execute_one(&format!(
                "select random(), i+random() from range(1) t(i) group by all{having}"
            ))
            .unwrap();
        assert_eq!(
            result.rows,
            [vec![Real(0.3448822301632264), Real(0.2729035806672899)]]
        );
    }
}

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

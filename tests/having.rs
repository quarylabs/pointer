use pointer::{Session, Value::*};

#[test]
fn having_forms_one_group_even_without_aggregates() {
    let results = Session::default()
        .execute(
            "select 42 having 42 > 20;
             select 1 from (values (1),(3)) t(a) having true;
             select 2 from range(0) having true;
             select 3 from range(2) having false;
             select 4 having null;
             select sum(42) having avg(42) > min(20);
             select count(*) from range(5) having count(*)=0;",
        )
        .unwrap();
    assert_eq!(results[0].rows, [vec![Int(42)]]);
    assert_eq!(results[1].rows, [vec![Int(1)]]);
    assert_eq!(results[2].rows, [vec![Int(2)]]);
    assert!(results[3].rows.is_empty());
    assert!(results[4].rows.is_empty());
    assert_eq!(results[5].rows, [vec![HugeInt(42)]]);
    assert!(results[6].rows.is_empty());
}

#[test]
fn implicit_having_uses_final_values_and_hides_predicate_aggregates() {
    let results = Session::default()
        .execute(
            "select count(*), sum(i), avg(i), 2+3 as x from range(0) t(i)
             having x=5 and count(*)=0 and sum(i) is null;
             select count(*) from range(5) where false having avg(range)>0;
             select count(i) as i from range(5) t(i) having i=5;
             select 2+2 as n, sum(i) as s from range(5) t(i)
             where i>0 having n=count(*) and s=10 and avg(i)=2.5;
             select * from (select count(*) as n from range(5) having max(range)=4) q
             union all select 3 order by all;",
        )
        .unwrap();
    assert_eq!(results[0].rows, [vec![BigInt(0), Null, Null, Int(5)]]);
    assert!(results[1].rows.is_empty());
    assert_eq!(results[2].rows, [vec![BigInt(5)]]);
    assert_eq!(results[3].rows, [vec![Int(4), HugeInt(10)]]);
    assert_eq!(results[4].rows, [vec![BigInt(3)], vec![BigInt(5)]]);
}

#[test]
fn implicit_having_widens_mixed_minimum_before_division() {
    let result = Session::default()
        .execute_one(
            "select min(i) as m from (values (3),(cast(4 as double))) t(i)
             having min(i)//2>1 and m//2>1",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Real(3.0)]]);
}

#[test]
fn implicit_group_exposes_no_input_columns_even_when_empty() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    for sql in [
        "select i from t having true",
        "select i+1 as i from t having i=5",
        "select * from t having false",
        "select count(*) from t having i>0",
        "select count(i) as i from t having t.i=0",
        "select 1 from t having sum(missing)=0",
        "select 1 from t having sum(max(i))=0",
        "select 1 from t having row_number() over ()=1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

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
fn exists_keeps_the_implicit_group_and_applies_having() {
    let results = Session::default()
        .execute(
            "select exists(select count(*) from range(0) having false);
             select exists(select count(*) from range(0) having true);
             select exists(select (select 2) as x where false having x=2);
             select exists(select count(*) as n from range(3) where false having n=0);",
        )
        .unwrap();
    assert_eq!(results[0].rows, [vec![Bool(false)]]);
    for result in &results[1..] {
        assert_eq!(result.rows, [vec![Bool(true)]]);
    }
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

use pointer::{Session, Value};

#[test]
fn unordered_pages_can_start_beyond_the_materialization_limit() {
    let mut db = Session::default();
    db.execute(
        "create table t as select * from range(1000000) r(i);
         insert into t values (7), (8), (9)",
    )
    .unwrap();
    let page = db
        .execute_one("select * from t limit 5 offset 1000000")
        .unwrap();
    assert_eq!(page.names, ["i"]);
    assert_eq!(page.rows, [7, 8, 9].map(|n| [Value::BigInt(n)]));
    for sql in [
        "select * from t limit 0",
        "select * from t limit 5 offset 1000004",
    ] {
        assert!(db.execute_one(sql).unwrap().rows.is_empty());
    }
    for sql in [
        "select * from t",
        "select * from t limit 1000001",
        "select * from t where i=7 limit 1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn copying_a_table_preserves_text_and_nullable_list_items() {
    let mut db = Session::default();
    db.execute(
        "set preserve_insertion_order=false;
         create table t as select 'abc' as s, regexp_extract_all('aba','(a)?b|a',1) as l;
         create table u as select * from t;
         drop table t",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from u").unwrap().rows,
        [[
            Value::Text("abc".into()),
            Value::TextList(vec![Some("a".into()), None])
        ]]
    );
}

#[test]
fn settings_resolve_variables_and_named_parameters_in_a_batch() {
    let mut db = Session::default();
    let output = db
        .execute(
            "set variable flag=0::hugeint;
         set preserve_insertion_order=getvariable('flag');
         prepare p as select $flag, current_setting('preserve_insertion_order');
         execute p;
         set session preserve_insertion_order=1::bigint;
         execute p;
         reset session preserve_insertion_order;
         execute p",
        )
        .unwrap();
    for (index, expected) in [(3, false), (5, true), (7, false)] {
        assert_eq!(
            output[index].rows,
            [[Value::HugeInt(0), Value::Bool(expected)]]
        );
    }
}

#[test]
fn scalar_assignment_preserves_the_query_depth_budget() {
    let mut db = Session::default();
    let query = format!(
        "{}select 1{}",
        "select * from (".repeat(24),
        ") t".repeat(24)
    );
    db.execute_one(&format!("set variable a=({query})"))
        .unwrap();
    assert_eq!(
        db.execute_one("select getvariable('a')").unwrap().rows,
        [[Value::Int(1)]]
    );
}

#[test]
fn scalar_assignments_keep_nested_union_order() {
    let mut db = Session::default();
    db.execute(
        "set preserve_insertion_order=false;
         set variable a=(select 3 as i union all values (1), (2) limit 1)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select getvariable('a')").unwrap().rows,
        [[Value::Int(3)]]
    );
}

#[test]
fn nested_unions_keep_aggregate_inputs_stable() {
    let mut db = Session::default();
    db.execute_one("set preserve_insertion_order=false")
        .unwrap();
    let sum = "select sum(i) from (select -1 as i union all values (2147483647), (1)) t";
    assert_eq!(
        db.execute_one(sum).unwrap().rows,
        [[Value::HugeInt(i32::MAX.into())]]
    );
    let min = "select m // 2 from (select min(i) as m from
        (select 3.0 as i union all values (3), (4)) t) s";
    assert_eq!(db.execute_one(min).unwrap().rows, [[Value::Real(1.5)]]);
}

fn order(db: &mut Session) -> Value {
    db.execute_one("select current_setting('PRESERVE_INSERTION_ORDER')")
        .unwrap()
        .rows[0][0]
        .clone()
}

#[test]
fn global_default_and_session_override_are_not_transactional() {
    let mut db = Session::default();
    let mut peer = db.connect();
    assert_eq!(order(&mut db), Value::Bool(true));
    peer.execute_one("begin").unwrap();
    db.execute("begin; set preserve_insertion_order=false; rollback")
        .unwrap();
    assert_eq!(order(&mut peer), Value::Bool(false));
    peer.execute("set session preserve_insertion_order to 'Yes'; rollback")
        .unwrap();
    assert_eq!(order(&mut peer), Value::Bool(true));
    assert_eq!(order(&mut peer.connect()), Value::Bool(false));
    peer.execute_one("reset session preserve_insertion_order")
        .unwrap();
    assert_eq!(order(&mut peer), Value::Bool(false));
    assert_eq!(order(&mut Session::default()), Value::Bool(true));
    db.execute_one("reset global preserve_insertion_order")
        .unwrap();
    assert_eq!(order(&mut peer), Value::Bool(true));
    let outputs = db
        .execute(
            "set threads=2; pragma preserve_insertion_order=off;
        select current_setting('threads'), current_setting('preserve_insertion_order');
        set preserve_insertion_order=default",
        )
        .unwrap();
    assert_eq!(outputs[2].rows, [[Value::Int(2), Value::Bool(false)]]);
    assert_eq!(order(&mut db), Value::Bool(true));
}

#[test]
fn validates_before_changing_the_setting() {
    let mut db = Session::default();
    db.execute_one("set global preserve_insertion_order=0")
        .unwrap();
    for sql in [
        "set preserve_insertion_order=null",
        "set preserve_insertion_order=regexp_extract_all('true','true')",
        "set preserve_insertion_order='maybe'",
        "pragma preserve_insertion_order='2'",
        "set local preserve_insertion_order=true",
        "reset local preserve_insertion_order",
        "set session threads=2",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
        assert_eq!(order(&mut db), Value::Bool(false));
    }
    db.execute_one("set session preserve_insertion_order=1")
        .unwrap();
    assert_eq!(order(&mut db), Value::Bool(true));
    db.execute_one("set session preserve_insertion_order=default")
        .unwrap();
    assert_eq!(order(&mut db), Value::Bool(false));
}

#[test]
fn unordered_union_can_grow_the_larger_branch_without_losing_duplicates() {
    let mut db = Session::default();
    let union = "select 3 as i union all values (1), (2), (1)";
    let rows = |a: [i32; 4]| a.map(|n| [Value::Int(n)]);
    assert_eq!(db.execute_one(union).unwrap().rows, rows([3, 1, 2, 1]));
    db.execute(&format!(
        "create table t(i int); set session preserve_insertion_order=false;
        insert into t {union}"
    ))
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        rows([1, 2, 1, 3])
    );
    assert_eq!(
        db.execute_one(&format!("{union} order by i desc"))
            .unwrap()
            .rows,
        rows([3, 2, 1, 1])
    );
    assert_eq!(
        db.execute_one(&format!("{union} limit 1")).unwrap().rows,
        [[Value::Int(1)]]
    );
    db.execute_one("reset session preserve_insertion_order")
        .unwrap();
    assert_eq!(db.execute_one(union).unwrap().rows, rows([3, 1, 2, 1]));
}

#[test]
fn prepared_arguments_and_union_use_execution_time_settings() {
    let mut db = Session::default();
    let mut peer = db.connect();
    db.execute(
        "prepare p as select ?, current_setting('preserve_insertion_order');
        prepare u as select 3 as i union all values (1), (2) limit 1",
    )
    .unwrap();
    let check = |db: &mut Session, preserve: bool, first: i32| {
        let results = db
            .execute("execute p(current_setting('preserve_insertion_order')); execute u")
            .unwrap();
        assert_eq!(
            results[0].rows,
            [[Value::Bool(preserve), Value::Bool(preserve)]]
        );
        assert_eq!(results[1].rows, [[Value::Int(first)]]);
    };
    check(&mut db, true, 3);
    peer.execute_one("set global preserve_insertion_order=false")
        .unwrap();
    check(&mut db, false, 1);
    db.execute_one("set session preserve_insertion_order=true")
        .unwrap();
    check(&mut db, true, 3);
    db.execute_one("reset session preserve_insertion_order")
        .unwrap();
    check(&mut db, false, 1);
}

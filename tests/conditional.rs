use pointer::{Session, Value::*};

#[test]
fn conditionals_bind_hidden_ranks_and_select_aliases() {
    let mut db = Session::default();
    db.execute_one("set variable n=if(true,2,0)").unwrap();
    let out = db
        .execute_one(
            "select i+1 as k from range(4) r(i)
         qualify case when row_number() over(order by i) <= getvariable('n')
                      then k else 0 end=2",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(2)]]);
}

#[test]
fn conditionals_bind_defaults_excluded_and_update_sources() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, v bigint default case when true then coalesce(null,7) else 0 end);
         insert into t(id) values(1)",
    ).unwrap();
    let out = db
        .execute_one(
            "insert into t values (1,2147483648) on conflict (id) do update
         set v=if(v=7,excluded.v,0) returning coalesce(v,0)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(2147483648)]]);
    let out = db
        .execute_one(
            "update t set v=coalesce(s.n,v) from (values (2147483649)) s(n)
         returning nullif(v,0)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(2147483649)]]);
}

#[test]
fn searched_case_is_lazy_but_binds_all_arms() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select case when null then 0 when true then 7 when 'bad'::int = 1 then 2
                      else 2147483647+1 end,
                case when false then 4 end,
                case when 2 then if(null, 0, 3) end * 2,
                case when false then 1 else 2 end::varchar",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(7), Null, Int(6), Text("2".into())]]);
    for sql in [
        "select case when true then 1 else missing end",
        "select case when true then 1 when missing then 2 end",
        "select case when false then 1 else 'bad'::int end",
        "select case when true then 1",
        "select case when true 1 end",
        "select case end",
        "select if(true, 1)",
        "select ifnull(1,2,3)",
        "select coalesce()",
        "select nullif(1)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn simple_case_uses_sql_equality_lists_and_first_match() {
    let out = Session::default()
        .execute_one(
            "select case i when null then 0 when < 0, 1 then 1 when 1, >= 3 then 2 else 3 end
           from (values (null), (-1), (1), (2), (3)) t(i)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(3)],
            vec![Int(1)],
            vec![Int(1)],
            vec![Int(3)],
            vec![Int(2)]
        ]
    );
}

#[test]
fn conditional_results_promote_before_arithmetic_and_on_empty_inputs() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select if(true,2147483647,0::bigint)+1, coalesce(null,1,'bad'::int,2::double),
                ifnull(null,4), nullif(1,1::bigint), nullif(2,null), nullif(null,1)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            BigInt(2147483648),
            Real(1.),
            Int(4),
            Null,
            Int(2),
            Null
        ]]
    );
    db.execute(
        "create table t as select case when i=0 then 1 else i end as n from range(0) r(i);
                insert into t values (if(true,2147483648,0));
                update t set n = case n when 2147483648 then n+1 end",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select n from t").unwrap().rows,
        [vec![BigInt(2147483649)]]
    );
}

#[test]
fn conditional_group_keys_and_aggregates() {
    let mut db = Session::default();
    db.execute("create table t as select case when i%2=0 then null else i//3 end as k, i from range(8) r(i)").unwrap();
    assert_eq!(
        db.execute_one("select k from (select k from t) s group by k")
            .unwrap()
            .rows,
        [
            vec![Null],
            vec![BigInt(0)],
            vec![BigInt(1)],
            vec![BigInt(2)]
        ]
    );
    assert_eq!(
        db.execute_one(
            "select coalesce(k,-1), sum(case when i>2 then i end) from t group by k order by 1"
        )
        .unwrap()
        .rows,
        [
            vec![BigInt(-1), HugeInt(10)],
            vec![BigInt(0), Null],
            vec![BigInt(1), HugeInt(8)],
            vec![BigInt(2), HugeInt(7)]
        ]
    );
    assert!(
        db.execute_one("select case when false then i else k end from t group by k")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select * from (values (2),(null),(1),(2),(null)) t(k) group by k")
            .unwrap()
            .rows,
        [vec![Int(2)], vec![Null], vec![Int(1)]]
    );
}

#[test]
fn quoted_conditional_calls_preserve_identifiers_and_lazy_branches() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            r#"select "if", "nullif", "iF"(true, "NuLlIf"("if", "nullif"), 'bad'::bigint),
                      "ifnull"("nullif", 0)
               from (values (2, 2), (3, 4)) t("if", "nullif")"#,
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(2), Int(2), Null, Int(2)],
            vec![Int(3), Int(4), BigInt(3), Int(4)]
        ]
    );
    for sql in [
        r#"select "coalesce"(1, 2)"#,
        r#"select "if"(true, 1)"#,
        r#"select "nullif"(1, 2, 3)"#,
        r#"select "if"(true, 1, missing)"#,
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn prepared_quoted_conditionals_rebind_on_execute() {
    let mut db = Session::default();
    db.execute_one(r#"prepare p as select "IF"($1::boolean, "NULLIF"($2::int, 0), 'bad'::int)"#)
        .unwrap();
    for (sql, expected) in [("execute p(true, 0)", Null), ("execute p(true, 5)", Int(5))] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![expected]]);
    }
    assert!(db.execute_one("execute p(false, 5)").is_err());
}

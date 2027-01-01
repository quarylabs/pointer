use pointer::{Session, Value::*};

#[test]
fn update_from_derived_cte_keeps_the_stored_target() {
    let mut db = Session::default();
    db.execute("create table t(v int); insert into t values (1)")
        .unwrap();
    db.execute_one("update t set v=s.x from (with t(x) as (values (42)) select * from t) s")
        .unwrap();
    assert_eq!(
        db.execute_one("select v from t").unwrap().rows,
        [vec![Int(42)]]
    );
}

#[test]
fn inspections_see_stored_tables_not_cte_bindings() {
    let mut db = Session::default();
    let shown = db
        .execute_one("with t as (select 1) select * from t cross join (show tables)")
        .unwrap();
    assert!(shown.rows.is_empty());
    db.execute_one("create table t(stored int)").unwrap();
    let described = db
        .execute_one(
            "with t(x) as (select 1), d as (select column_name from t cross join (describe main.t))
             select * from d",
        )
        .unwrap();
    assert_eq!(described.rows, [vec![Text("stored".into())]]);
}

#[test]
fn limited_sort_validates_mixed_cte_rows() {
    assert!(
        Session::default()
            .execute_one("with t(x) as (values (1), ('text')) select * from t order by x limit 1")
            .is_err()
    );
}

#[test]
fn recursive_member_resolves_local_definitions_first() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "with recursive t as (with t(x) as (values (2))
         select 1 union all select x from t) select * from t",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1)], vec![Int(2)]]);

    db.execute_one("create table t as select 9 as x").unwrap();
    assert!(
        db.execute_one(
            "with recursive t as (with local_rows as (select * from t)
         select 1 union all select x from local_rows) select * from t"
        )
        .is_err()
    );
}

#[test]
fn recursive_anchor_can_read_an_outer_binding() {
    let out = Session::default().execute_one("with t(n) as (values (1)) select * from (with recursive t(n) as (select n from t union all select n+1 from t where n<2) select * from t) order by n").unwrap();
    assert_eq!(out.rows, [vec![Int(1)], vec![Int(2)]]);
}

#[test]
fn anchor_values_have_the_declared_type_before_recursion() {
    let out = Session::default().execute_one("with recursive r(x) as (values (2147483647),(1.5) union all select x+1 from r where x=2147483647) select * from r order by x").unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Real(1.5)],
            vec![Real(2147483647.0)],
            vec![Real(2147483648.0)]
        ]
    );
}

#[test]
fn empty_anchor_can_seed_an_anti_join() {
    let out = Session::default().execute_one("with recursive r(x) as (select 1 where false union all select a.i from (values(1)) a(i) anti join r on a.i=r.x) select * from r").unwrap();
    assert_eq!(out.rows, [vec![Int(1)]]);
}

#[test]
fn chains_reuse_and_per_reference_aliases() {
    let out = Session::default()
        .execute_one(
            "WITH src(x) AS MATERIALIZED (VALUES (2),(1)),
              doubled AS NOT MATERIALIZED (SELECT x, x+x AS y FROM src)
         SELECT a.z, b.y FROM src a(z) JOIN doubled b ON a.z=b.x
         UNION ALL SELECT x, x FROM src ORDER BY ALL LIMIT 3",
        )
        .unwrap();
    assert_eq!(out.names, ["z", "y"]);
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(1)],
            vec![Int(1), Int(2)],
            vec![Int(2), Int(2)]
        ]
    );
}

#[test]
fn nested_definitions_capture_earlier_bindings_only() {
    let mut db = Session::default();
    db.execute("create table t as select 7 as i").unwrap();
    let out = db
        .execute_one(
            "with t as (select i+1 as i from t),
              unused as (select * from missing)
         select t.i, u.i from t, (with t as (select i+1 as i from t)
                                  select i from t) u",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(8), Int(9)]]);
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(7)]]
    );
    assert!(db.execute_one("select * from unused").is_err());
    assert!(
        db.execute_one("with a as (select * from b), b as (select 2) select * from a")
            .is_err()
    );
    assert_eq!(
        db.execute_one(
            "with a as (select * from missing)
        select * from (with a as (select 1) select * from a)"
        )
        .unwrap()
        .rows,
        [vec![Int(1)]]
    );
}

#[test]
fn ctes_never_replace_insert_targets_or_escape_on_error() {
    let mut db = Session::default();
    db.execute(
        "create table dst as with t(n) as (select 0 where false) select * from t;
                insert into dst with dst(n) as (select 42) select * from dst",
    )
    .unwrap();
    assert!(
        db.execute_one("with dst as (select 3) select nope from dst")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select n from dst").unwrap().rows,
        [vec![Int(42)]]
    );
    assert!(db.execute_one("select * from t").is_err());
}

#[test]
fn recursive_references_read_only_the_previous_iteration() {
    let out = Session::default()
        .execute_one(
            "with recursive seed(i) as (values (1)),
         r(n) as (select i from seed union all
                  select a.n+b.n from r a, r b where a.n < 4)
         select n from r order by n",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1)], vec![Int(2)], vec![Int(4)]]);
    let out = Session::default()
        .execute_one(
            "with recursive r(i) as (select 1 where false union all select i from r)
         select * from r",
        )
        .unwrap();
    assert_eq!(out.names, ["i"]);
    assert!(out.rows.is_empty());
}

#[test]
fn invalid_bindings_and_unbounded_recursion_fail() {
    for sql in [
        "with a as (select 1), A as (select 2) select * from a",
        "with a(x,y) as (select 1) select * from a",
        "with a as (select * from a) select * from a",
        "with recursive a as (select * from a union all select 1) select * from a",
        "with recursive r(i) as (select 1 where false union all select i,i from r) select * from r",
        "with recursive r(i) as (select 1 union all select i from r limit 2) select * from r",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
    let err = Session::default()
        .execute_one(
            "with recursive r(i) as (select 1 union all select i+1 from r) select * from r",
        )
        .unwrap_err();
    assert!(err.contains("iteration limit"), "{err}");
}

#[test]
fn recursive_distinct_casts_directly_to_bigint_anchor() {
    let out = Session::default()
        .execute_one(
            "with recursive r(n) as (select 0::bigint union all
         select distinct x+9007199254740992 from r, (values (1),(2.0)) t(x) where n=0)
         select n from r order by n",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![BigInt(0)],
            vec![BigInt(9007199254740993)],
            vec![BigInt(9007199254740994)]
        ]
    );
}

#[test]
fn cte_filter_compares_double_values_like_a_derived_table() {
    let out = Session::default()
        .execute_one(
            "with t(x) as (values(9007199254740993),(9007199254740992e0))
         select count(*) from t where x=9007199254740992",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(2)]]);
}

#[test]
fn membership_reads_local_bindings_and_each_recursive_frontier() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("with t(i) as (values (1),(2)) select 1 in (select i from t)")
            .unwrap()
            .rows,
        [vec![Bool(true)]]
    );
    let out = db
        .execute_one(
            "with recursive r(i) as (select 1 union all
        select i+1 from r where i in (select i from r) and i<3)
        select * from r order by i",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1)], vec![Int(2)], vec![Int(3)]]);
}

#[test]
fn scalar_and_exists_refresh_on_each_recursive_iteration() {
    let out = Session::default()
        .execute_one(
            "with recursive r(i) as (select 1 union all
             select (select max(i) from r)+1 from r
             where exists(select * from r where i<3))
             select * from r order by i",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1)], vec![Int(2)], vec![Int(3)]]);
}

#[test]
fn computed_insert_reads_the_shadowing_cte() {
    let mut db = Session::default();
    db.execute(
        "create table src as select i from range(2) r(i);
                create table dst(i bigint, v varchar)",
    )
    .unwrap();
    db.execute_one(
        "insert into dst with src(i) as (select 42::bigint)
                    select i, concat('v', i) from src",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from dst").unwrap().rows,
        [vec![BigInt(42), Text("v42".into())]]
    );
}

#[test]
fn recursive_member_continues_the_seeded_random_stream() {
    let mut db = Session::default();
    db.execute_one("select setseed(0.5)").unwrap();
    let out = db
        .execute_one(
            "with recursive r(i,x) as (select 1, 0::double union all
         select i+1, random() from r where i<4) select i,x from r order by i",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Real(0.0)],
            vec![Int(2), Real(0.8511131886287325)],
            vec![Int(3), Real(0.5648600187307824)],
            vec![Int(4), Real(0.06413051319743243)],
        ]
    );
}

#[test]
fn csv_cte_preserves_hidden_sort_keys() {
    let mut db = Session::with_csv_reader(|_| Ok("id,name\n2,Bob\n1,Ada\n".into()));
    let out = db
        .execute_one(
            "with people as (select * from read_csv('people.csv'))
             select name from people order by id + 1",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Text("Ada".into())], vec![Text("Bob".into())]]
    );
}

#[test]
fn correlated_exists_uses_local_and_recursive_cte_scopes() {
    let mut db = Session::default();
    let shadow = "with v(x) as (values(1)) select i from range(4) t(i)
        where exists(with v(x) as (values(2)) select 1 from v where v.x=t.i)";
    assert_eq!(db.execute_one(shadow).unwrap().rows, [[BigInt(2)]]);
    let recursive = "with recursive r(i) as (select 1 union all
        select i+1 from r t where exists(select 1 from r v where v.i=t.i and v.i<3))
        select * from r order by i";
    assert_eq!(
        db.execute_one(recursive).unwrap().rows,
        [[Int(1)], [Int(2)], [Int(3)]]
    );
}

#[test]
fn recursive_refresh_does_not_reset_the_correlated_probe_budget() {
    let mut db = Session::default();
    let sql = "with recursive r(i) as (select 1 union all
        select i+1 from r where i<3 and not exists(
            select 1 from range(500001) b(j) where j=i+600000))
        select * from r order by i";
    assert_eq!(db.execute_one(sql).unwrap_err(), "cross product limit");
    assert_eq!(
        db.execute_one(&sql.replace("i<3", "i<2")).unwrap().rows,
        [[Int(1)], [Int(2)]]
    );
}

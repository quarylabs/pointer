use pointer::{Session, Value::*};

#[test]
fn compact_insert_respects_virtual_sources_and_destinations() {
    let mut db = Session::default();
    db.execute(
        "create table s(i bigint, j bigint as (i+1));
         insert into s values (4);
         create table t(i bigint, v varchar);
         insert into t select j, concat('n', j) from s;
         create table d(i bigint, v varchar as (concat('n', i)))",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![BigInt(5), Text("n5".into())]]
    );
    assert!(
        db.execute_one("insert into d select i, concat('n', i) from t")
            .is_err()
    );
    db.execute_one("insert into d select i from t").unwrap();
    assert_eq!(
        db.execute_one("select * from d").unwrap().rows,
        [vec![BigInt(5), Text("n5".into())]]
    );
}

#[test]
fn declaration_order_is_not_evaluation_or_insert_order() {
    let mut db = Session::default();
    db.execute(
        "create table t(last_value as (concat(label, label)),
             x int, label generated always as (concat(y, x)),
             n bigint generated always as (x+1) virtual, y text default 'a',);
         insert into t values (2,'b'), (null,'c');
         insert into t(x) select 3",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by n limit 3")
            .unwrap()
            .rows,
        [
            vec![
                Text("b2b2".into()),
                Int(2),
                Text("b2".into()),
                BigInt(3),
                Text("b".into())
            ],
            vec![
                Text("a3a3".into()),
                Int(3),
                Text("a3".into()),
                BigInt(4),
                Text("a".into())
            ],
            vec![
                Text("cc".into()),
                Null,
                Text("c".into()),
                Null,
                Text("c".into())
            ],
        ]
    );
    assert_eq!(
        db.execute_one("select n from t order by n desc limit 1")
            .unwrap()
            .rows,
        [vec![BigInt(4)]]
    );
    assert_eq!(
        db.execute_one("describe t").unwrap().rows[0][1],
        Text("VARCHAR".into())
    );
    db.execute("create table snapshot as select * from t; update snapshot set n=7")
        .unwrap();
}

#[test]
fn validate_the_entire_post_image_before_publishing() {
    let mut db = Session::default();
    db.execute(
        "create table t(x text, flag boolean as (x), y int, n as(y+1));
                insert into t values ('yes',1), ('off',2)",
    )
    .unwrap();
    for sql in [
        "insert into t values ('true',3), ('bad',4)",
        "insert into t(flag) values(true)",
        "insert into t values ('true',true,1,2)",
        "update t set flag=true where false",
        "update t set y=2147483645+y",
        "update t set x='invalid' where n=3",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select flag,n from t order by n")
            .unwrap()
            .rows,
        [vec![Bool(true), Int(2)], vec![Bool(false), Int(3)]]
    );
    assert_eq!(
        db.execute_one("update t set y=n where flag returning y,n")
            .unwrap()
            .rows,
        [vec![Int(2), Int(3)]]
    );
    assert_eq!(
        db.execute_one("delete from t where n=3 returning n")
            .unwrap()
            .rows,
        [vec![Int(3)], vec![Int(3)]]
    );
}

#[test]
fn generated_columns_bind_to_target_but_not_excluded() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, g as (x+1), x int);
                insert into t values (1,4)",
    )
    .unwrap();
    for assignment in ["g=1", "x=excluded.g", "x=2147483647"] {
        assert!(
            db.execute_one(&format!(
                "insert into t values (1,7) on conflict(id) do update set {assignment}"
            ))
            .is_err()
        );
    }
    assert_eq!(
        db.execute_one(
            "insert into t values (1,7) on conflict(id) do update set x=t.g returning *"
        )
        .unwrap()
        .rows,
        [vec![Int(1), Int(6), Int(5)]]
    );
    assert_eq!(
        db.execute_one("update t set x=g+v from (values (2)) s(v) where g=6 returning g")
            .unwrap()
            .rows,
        [vec![Int(9)]]
    );
}

#[test]
fn reject_invalid_definitions_without_creating_a_table() {
    let mut db = Session::default();
    for columns in [
        "a as (1)",
        "a int, b as (b+1)",
        "a int, b as (c+1), c int as (b)",
        "a int, b as (missing)",
        "a int, b as (t.a)",
        "a int, b as (a) stored",
        "a int, b as (a), primary key(b)",
        "a int, b as (a in (select 1))",
    ] {
        assert!(
            db.execute_one(&format!("create table t({columns})"))
                .is_err(),
            "{columns}"
        );
    }
    db.execute_one("create table t(a int, b as (a))").unwrap();
}

#[test]
fn rename_drop_and_restart_preserve_dependencies() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        r#"create table t(x int, z as (y+1), y as (x+1), v int, label as (concat('v''s ',v)));
        insert into t values (1,2);
        alter table t rename column v to "a b";
        alter table t rename column y to yy"#,
    )
    .unwrap();
    for change in [
        "drop x",
        "alter x type bigint",
        "alter yy type text",
        "alter z set default 5",
        "add primary key(z)",
    ] {
        assert!(
            db.execute_one(&format!("alter table t {change}")).is_err(),
            "{change}"
        );
    }
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("select z,yy from t").unwrap().rows,
        [vec![Int(3), Int(2)]]
    );
    db.execute("alter table t drop x cascade; insert into t values(4)")
        .unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(
        db.execute_one("select * from t order by all").unwrap().rows,
        [
            vec![Int(2), Text("v's 2".into())],
            vec![Int(4), Text("v's 4".into())]
        ]
    );
    assert!(
        db.execute_one(r#"alter table t drop "a b" cascade"#)
            .is_err()
    );
}

#[test]
fn direct_values_sort_by_physical_destination_types_before_generating() {
    let mut db = Session::default();
    db.execute_one("create table t(x int, g boolean as (x), y int)")
        .unwrap();
    for (sql, expected) in [
        (
            "insert into t values (2,'10'), (0,'2') order by y limit 1 returning *",
            vec![Int(0), Bool(false), Int(2)],
        ),
        (
            "insert into t(y,x) values ('2',0), ('10',2) order by y desc limit 1 returning *",
            vec![Int(2), Bool(true), Int(10)],
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [expected]);
    }
}

#[test]
fn malformed_generated_expression_rejects_the_batch_before_writes() {
    let mut db = Session::default();
    db.execute_one("create table log(i int)").unwrap();
    assert!(
        db.execute("insert into log values (1); create table t(x int, y as (x+))")
            .is_err()
    );
    assert!(db.execute_one("select * from log").unwrap().rows.is_empty());
}

// Exact next draws from DuckDB 0a7e8df597 with one thread.
#[test]
fn unused_virtual_cast_does_not_fail_or_advance_the_stream() {
    let mut db = Session::default();
    db.execute(
        "set threads=1;
         create table t(i int, g tinyint as (random()*200), k as (j+3), j as (i+2));
         select setseed(0.42)",
    )
    .unwrap();
    assert!(db.execute_one("insert into t values(1)").is_err());
    assert_eq!(
        db.execute_one("select count(*) from t").unwrap().rows,
        [vec![BigInt(0)]]
    );
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.44176862017860546)]]
    );
    db.execute("select setseed(0); insert into t values (1)")
        .unwrap();
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.7874595015335146)]]
    );
    db.execute_one("select setseed(0.42)").unwrap();
    for (sql, expected) in [
        ("select i from t", Int(1)),
        ("select count(*) from t", BigInt(1)),
        ("select k from t where j=3", Int(6)),
        ("select k from t group by k", Int(6)),
        ("select k from (select * from t) q", Int(6)),
        (
            "select a.z from (values (1)) s(v) join t a(w,x,z,y) on a.w=s.v",
            Int(6),
        ),
        ("select exists(select g from t)", Bool(true)),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![expected]], "{sql}");
    }
    for sql in [
        "select g from t where i=7",
        "select g from t where i>2",
        "select g from t limit 0",
        "select i from (select * from t) q order by g+1 limit 0",
        "select g from (select * from t) q limit 0",
        "select i from (select * from t) q where g>0 limit 0",
    ] {
        assert!(db.execute_one(sql).unwrap().rows.is_empty());
    }
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.747204143391125)]]
    );
    assert!(
        db.execute_one("select i from (select * from t) q order by missing+1 limit 0")
            .is_err()
    );
    for sql in [
        "select g from t",
        "select * from t",
        "select i from t where g>0",
    ] {
        db.execute_one("select setseed(0.42)").unwrap();
        assert!(db.execute_one(sql).is_err());
        assert_eq!(
            db.execute_one("select random()").unwrap().rows,
            [vec![Real(0.44176862017860546)]]
        );
    }
}

#[test]
fn virtual_references_use_independent_streams_on_the_reading_connection() {
    let mut db = Session::default();
    db.execute(
        "set threads=1; select setseed(0.42);
         create table t(i int, r as(random()), s as(r+1)); insert into t values(1)",
    )
    .unwrap();
    let mut other = db.connect();
    other.execute_one("select setseed(0.42)").unwrap();
    assert_eq!(
        other.execute_one("select r, s from t").unwrap().rows,
        [vec![Real(0.747204143391125), Real(1.4417686201786055)]]
    );
    assert_eq!(
        other.execute_one("select random()").unwrap().rows,
        [vec![Real(0.18256470778688086)]]
    );
    assert_eq!(
        db.execute_one("select s from t").unwrap().rows,
        [vec![Real(1.1825647077868808)]]
    );
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.7935885720545943)]]
    );
}

#[test]
fn generated_division_retains_the_create_time_operator() {
    let mut db = Session::default();
    db.execute("set integer_division=true; create table t(i int, j as(i/2)); set integer_division=false; insert into t values (3),(5)").unwrap();
    assert_eq!(
        db.execute_one("select i from (select * from t) q order by j+1 desc")
            .unwrap()
            .rows,
        [vec![Int(5)], vec![Int(3)]]
    );
    assert_eq!(
        db.execute_one("select j from t").unwrap().rows,
        [vec![Int(1)], vec![Int(2)]]
    );
}

#[test]
fn expanded_volatile_aliases_are_rejected_before_evaluation() {
    let mut db = Session::default();
    db.execute("set threads=1; create table t(i int,g as(random()),h as(g+1)); insert into t values(1); select setseed(0.42)").unwrap();
    for sql in [
        "select g as a, row_number() over() as n from t qualify a>0.5",
        "select h as a, row_number() over() as n from t qualify a>1 limit 0",
        "select g as a from t order by a+1",
    ] {
        assert!(db.execute_one(sql).unwrap_err().contains("side effects"));
    }
    assert_eq!(
        db.execute_one("select g as a from t order by a")
            .unwrap()
            .rows,
        [vec![Real(0.747204143391125)]]
    );
}

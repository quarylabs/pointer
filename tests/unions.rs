use pointer::{Session, Value};

fn rows(db: &mut Session, sql: &str) -> Vec<Vec<String>> {
    db.execute_one(sql)
        .unwrap()
        .rows
        .iter()
        .map(|r| r.iter().map(ToString::to_string).collect())
        .collect()
}

#[test]
fn union_value_preserves_the_named_member_even_for_null() {
    let mut db = Session::default();
    assert_eq!(
        rows(
            &mut db,
            r#"select typeof(union_value("MyTag" => null::smallint)),
            union_tag(union_value("MyTag" := null::smallint)),
            typeof(union_value(x := null)), union_value(x := null) is null"#
        ),
        [[
            "UNION(MyTag SMALLINT)",
            "MyTag",
            r#"UNION(x "NULL")"#,
            "false"
        ]]
    );
    db.execute(
        "create table t(k int, u union(a bigint,b bigint) default union_value(b := null::int));
        insert into t(k) values (1);
        insert into t(u) values (union_value(a := null));
        insert into t(u) select union_value(B := i) from (values (2),(null::int)) t(i)",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "select union_tag(u), u is null, u.a, u.b from t"),
        [
            ["b", "false", "NULL", "NULL"],
            ["a", "false", "NULL", "NULL"],
            ["b", "false", "NULL", "2"],
            ["b", "false", "NULL", "NULL"]
        ]
    );
}

#[test]
fn union_value_combines_same_tag_integer_widths() {
    let mut db = Session::default();
    db.execute(
        "create table t(u union(a bigint,b varchar));
        insert into t select union_value(a:=1) union all select union_value(A:=2::bigint)",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "select union_tag(u),u.a from t"),
        [["a", "1"], ["a", "2"]]
    );
}

#[test]
fn union_value_casts_in_tuples_and_values() {
    let mut db = Session::default();
    assert_eq!(
        rows(
            &mut db,
            "select (union_value(num := 1)::UNION(num INT, str VARCHAR), 2),
            union_tag(u), union_extract(u,'num'), u.str, v
            from (values (union_value(num := 1)::UNION(num INT, str VARCHAR), 3)) rhs(u,v)"
        ),
        [["(1, 2)", "num", "1", "NULL", "3"]]
    );
    assert_eq!(
        rows(&mut db, "select union_tag(u),union_tag(u.u),u.u.rght from
            (select union_value(u:=union_value(rght:=2))::union(lft int,u union(lft varchar,rght int)) u) t"),
        [["u", "rght", "2"]]
    );
}

#[test]
fn union_value_try_cast_keeps_valid_list_elements() {
    assert_eq!(
        rows(
            &mut Session::default(),
            "select union_tag(u), u.x from
        (select try_cast(union_value(x := ['1','bad']) as union(x int[])) u) t"
        ),
        [["x", "[1, NULL]"]]
    );
}

#[test]
fn union_value_requires_one_named_argument_and_matching_target() {
    let mut db = Session::default();
    for sql in [
        "select union_value()",
        "select union_value(1)",
        "select union_value(i) from (select 1 i)",
        "select union_value(x := 1, y := 2)",
        "select union_value('x' := 1)",
        "select union_value(x = 1)",
        "select union_value(x := 1)::union(y int)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        rows(
            &mut db,
            "select try_cast(union_value(x := 'bad') as union(x int)) is null"
        ),
        [["true"]]
    );
}

#[test]
fn typed_nulls_survive_writes_delete_and_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(k int, u union(i int, s varchar) default null::varchar);
        insert into t values (0, 'old');
        delete from t;
        insert into t(u,k) values (1,1), (null,2), (null::varchar,3), (null::int,4);
        insert into t(k) values (5);
        insert into t select 6, null::int;
        update t set u=null::varchar where k=1",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    assert_eq!(
        rows(&mut db, "select union_tag(u), u is null, u.i, u.s from t"),
        [
            ["s", "false", "NULL", "NULL"],
            ["NULL", "true", "NULL", "NULL"],
            ["s", "false", "NULL", "NULL"],
            ["i", "false", "NULL", "NULL"],
            ["s", "false", "NULL", "NULL"],
            ["i", "false", "NULL", "NULL"]
        ]
    );
    let result = db.execute_one("select u from t where k=4").unwrap();
    let Value::Union(u) = &result.rows[0][0] else {
        panic!()
    };
    assert_eq!(u.member(), ("i", &Value::Null));
}

#[test]
fn filter_active_member_before_slicing_and_keep_table_qualifiers() {
    let mut db = Session::default();
    db.execute(
        "create table t(u union(num int, str varchar), str int);
        insert into t values (1,10), ('bar',20), (2,30), ('foo',40), (3,50), ('baz',60)",
    )
    .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "select u.str, u.u.str, union_extract(u.u, 'STR'), u.u.num
        from t u where u.u.str is not null limit 1 offset 1"
        ),
        [["40", "foo", "foo", "NULL"]]
    );
    assert_eq!(
        rows(&mut db, "select u from t where u.str is not null offset 1"),
        [["foo"], ["baz"]]
    );
    assert_eq!(rows(&mut db, "select 1 union all select 2"), [["1"], ["2"]]);
}

#[test]
fn nested_defaults_and_implicit_numeric_promotion() {
    let mut db = Session::default();
    db.execute("create table t(k varchar, u union(numeric union(i int, f float), str varchar) default 13.37::float);
        insert into t(k) values ('a'), ('b');
        insert into t select 'range', i from range(2) r(i);
        insert into t values ('int', 1), ('text','hi')").unwrap();
    assert_eq!(
        rows(
            &mut db,
            "select union_tag(u), union_tag(u.numeric), u.numeric.f, u.numeric.i from t"
        ),
        [
            ["numeric", "f", "13.37", "NULL"],
            ["numeric", "f", "13.37", "NULL"],
            ["numeric", "f", "0.0", "NULL"],
            ["numeric", "f", "1.0", "NULL"],
            ["numeric", "i", "NULL", "1"],
            ["str", "NULL", "NULL", "NULL"]
        ]
    );
    assert_eq!(
        rows(
            &mut db,
            "select ({x:1::union(n int, s varchar)}).x.n,
        ({x:2}::union(r struct(x int), s varchar)).r.x,
        union_tag(null::int::union(n int, s varchar))"
        ),
        [["1", "2", "n"]]
    );
}

#[test]
fn reject_invalid_declarations_ambiguous_casts_and_unknown_fields() {
    let mut db = Session::default();
    db.execute_one("create table t(u union(i int, j int, s varchar))")
        .unwrap();
    for sql in [
        "create table bad(u union(x int, X varchar))",
        "create table bad(u union)",
        "insert into t values ('ok'), (42)",
        "insert into t values (true)",
        "select u.missing from t",
        "select union_tag(1)",
        "select union_extract({x:1}, 'x')",
        "select struct_extract(u, 's') from t",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert!(rows(&mut db, "select * from t").is_empty());
    assert_eq!(
        rows(&mut db, "select try_cast(1 as union(i int,j int)) is null"),
        [["true"]]
    );
}

#[test]
fn nested_casts_keep_null_member_types() {
    assert_eq!(
        rows(
            &mut Session::default(),
            "select
        union_tag((({x:null::int})::struct(x union(i int,s varchar))).x),
        union_tag(([null::int]::union(i int,s varchar)[])[1]),
        union_tag((try_cast([null::varchar] as union(i int,s varchar)[]))[1])"
        ),
        [["i", "i", "s"]]
    );
}

#[test]
fn altering_to_union_rebinds_typed_and_bare_null_defaults() {
    let mut db = Session::default();
    db.execute(
        "create table t(k int, a int default null::int, b int default null);
        insert into t(k) values (1);
        alter table t alter column a type union(i int,s varchar);
        alter table t alter column b type union(i int,s varchar);
        insert into t(k) values (2)",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "select union_tag(a), union_tag(b) from t"),
        [["i", "i"], ["i", "NULL"]]
    );
}

#[test]
fn migrations_reuse_original_default_constants_without_reparsing() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(k int, n int default 1, d double default 1e0,
        threads int default current_setting('threads'), z int default null::int)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute(
        "alter table t alter column n type union(i int,s varchar);
        alter table t alter column d type union(d double,n decimal(2,1));
        alter table t alter column threads type union(i int,s varchar);
        alter table t alter column z type union(i int,s varchar);
        insert into t(k) values (1)",
    )
    .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "select union_tag(n),union_tag(d),union_tag(threads),union_tag(z) from t"
        ),
        [["i", "d", "i", "i"]]
    );
    db.execute(
        "alter table t alter column n type int using union_extract(n,'i');
        insert into t(k) values (2)",
    )
    .unwrap();
    assert_eq!(rows(&mut db, "select n from t"), [["1"], ["1"]]);
}

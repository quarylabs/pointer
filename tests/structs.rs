use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn remap_preserves_list_lengths_and_default_types() {
    let mut session = Session::default();
    session
        .execute(
            "create table src(id int, items struct(i int)[]);
        insert into src values (1, [{i: 1}, NULL, {i: 2}]), (2, []), (3, NULL), (4, [{i: 3}]);
        create table dst as select id, remap_struct(items, NULL::struct(k bigint)[], NULL,
            struct_pack(list := struct_pack(k := NULL::bigint))) as items from src;",
        )
        .unwrap();
    let out = session
        .execute_one("select items, typeof(items[1].k) from dst order by id")
        .unwrap();
    let expected = [
        "[{'k': NULL}, {'k': NULL}, {'k': NULL}]",
        "[]",
        "NULL",
        "[{'k': NULL}]",
    ];
    assert_eq!(out.rows.len(), expected.len());
    for (row, value) in out.rows.iter().zip(expected) {
        assert_eq!(row[0].to_string(), value);
        assert_eq!(row[1].to_string(), "BIGINT");
    }
}

#[test]
fn remap_limits_repeated_defaults_even_inside_length() {
    let sql = format!(
        "select length(remap_struct(xs, NULL::varchar[], NULL,
        {{list:'{}'}})) from (select list(i) xs from range(4096) t(i)) a",
        "x".repeat(8192)
    );
    assert!(
        Session::default()
            .execute_one(&sql)
            .unwrap_err()
            .contains("list materialization limit")
    );
}

#[test]
fn remap_nested_sources_and_defaults() {
    assert_eq!(
        row("select
        remap_struct({p:[{i:1},NULL,{i:2}]},NULL::struct(p struct(x bigint,k varchar)[]),
            {p:('p',{list:('array',{x:'i'})})},{p:{list:{k:NULL::varchar}}}),
        remap_struct([[{i:1},{i:2}],[],NULL],NULL::struct(k int)[][],
            {list:('list',{})},{list:{list:{k:NULL::int}}}),
        remap_struct([1,NULL,3], NULL::int[], NULL, {list:7}),
        remap_struct({a:1},NULL::struct(x int,y int),{x:'a',y:'a'},NULL)"),
        [
            "{'p': [{'x': 1, 'k': NULL}, NULL, {'x': 2, 'k': NULL}]}",
            "[[{'k': NULL}, {'k': NULL}], [], NULL]",
            "[7, 7, 7]",
            "{'x': 1, 'y': 1}"
        ]
    );
}

#[test]
fn remap_rejects_invalid_plans_before_execution() {
    for args in [
        "{a:1}, NULL::struct(x int), NULL, NULL",
        "{a:1}, NULL::struct(x int), NULL, {x:NULL}",
        "{a:1}, NULL::struct(x int), {x:'a'}, {x:2}",
        "{a:1}, NULL::struct(x int), {x:'b'}, NULL",
        "{a:1}, NULL::struct(x int,y bigint), {x:'a',y:'a'}, NULL",
        "{a:1}, NULL::struct(x int), NULL, {x:i}",
        "{a:1}, NULL::struct(x int), {x:i::varchar}, NULL",
        "{a:1}, NULL::struct(x int[]), NULL, {x:{list:1}}",
        "{s:{i:1}}, NULL::struct(s struct(i int)), {s:('s',{i:'i'})}, {s:NULL}",
    ] {
        let sql = format!("select remap_struct({args}) from range(0) t(i)");
        assert!(Session::default().execute_one(&sql).is_err(), "{sql}");
    }
}

#[test]
fn ordered_fields_and_nested_access() {
    assert_eq!(
        row("select struct_pack(X := 1, y := [2,3]), {'':4}[''],
        ({'Hello':{world:42}}).hello.world, [{x: [10,20]}][1].x[2],
        struct_extract({Ab:1},'ab'),struct_extract_at({b:2,a:3},2),
        typeof((null::struct(a int, z varchar[])).z), (null::struct(a int)).a"),
        [
            "{'X': 1, 'y': [2, 3]}",
            "4",
            "42",
            "20",
            "1",
            "3",
            "VARCHAR[]",
            "NULL"
        ]
    );
    let result = Session::default().execute_one("select {MiXeD:1}").unwrap();
    let Value::Struct(s) = &result.rows[0][0] else {
        panic!()
    };
    assert_eq!(
        s.fields().collect::<Vec<_>>(),
        [(Some("MiXeD"), &Value::Int(1))]
    );
}

#[test]
fn positional_and_named_casts() {
    assert_eq!(
        row("select typeof({}), typeof(()), row(7,), (1,2)[2],
        row(1,'22')::struct(a integer,b integer),
        {a:['1','2'], b:3}::struct(b int,A int[],c boolean),
        try_cast({x:'bad',y:'4'} as struct(x int,y int)),
        [row('3'),{k:'4'}]::struct(k int)[]"),
        [
            "STRUCT",
            "TUPLE",
            "(7,)",
            "2",
            "{'a': 1, 'b': 22}",
            "{'b': 3, 'A': [1, 2], 'c': NULL}",
            "{'x': NULL, 'y': 4}",
            "[{'k': 3}, {'k': 4}]"
        ]
    );
}

#[test]
fn bind_keys_before_execution() {
    for sql in [
        "select {a:1,A:2}",
        "select null::struct(a int,A int)",
        "select (null::struct(a int)).missing from range(0)",
        "select {x:1}[1]",
        "select row(1)[0]",
        "select (null::tuple(int))[2]",
        "select struct_extract({x:42},k) from (values ('x')) t(k)",
        "select struct_concat({a:1},{A:2})",
        "select struct_insert({a:1}, A:=3)",
        "select struct_update({x:0},a:=1,A:=2)",
        "select row(1)::struct(x int,y int)",
        "select {a:1}::struct(b int)",
        "select {a:1}+{a:2}",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
    let nested = format!(
        "select null::{}int{}",
        "struct(x ".repeat(65),
        ")".repeat(65)
    );
    assert!(Session::default().execute_one(&nested).is_err());
}

#[test]
fn nullable_struct_storage_and_atomic_inserts() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int,s struct(x tinyint,z struct(y int)));
        insert into t values (1,{x:3,z:{y:4}}),(2,null),(3,row(null,null))",
    )
    .unwrap();
    assert!(
        db.execute_one("insert into t values (4,{x:1}),(5,{x:300})")
            .is_err()
    );
    let out = db
        .execute_one("select t.id,s.x,t.s.z.y,s is null from t order by (s).x,id")
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![
                Value::Int(1),
                Value::TinyInt(3),
                Value::Int(4),
                Value::Bool(false)
            ],
            vec![Value::Int(2), Value::Null, Value::Null, Value::Bool(true)],
            vec![Value::Int(3), Value::Null, Value::Null, Value::Bool(false)]
        ]
    );
}

#[test]
fn modifications_and_nested_order() {
    assert_eq!(
        row(
            "select struct_update({a:1,b:2}, c:=4,a:='x'), struct_insert({a:1},b:=2),
        struct_concat(null::struct(a int),{b:42}), {a:null} > {a:1}, {x:null}={x:null},
        [{a:1},{b:2}], if(true,{i:1},{j:2})"
        ),
        [
            "{'a': x, 'b': 2, 'c': 4}",
            "{'a': 1, 'b': 2}",
            "{'a': NULL, 'b': 42}",
            "true",
            "true",
            "[{'a': 1, 'b': NULL}, {'a': NULL, 'b': 2}]",
            "{'j': NULL, 'i': 1}"
        ]
    );
    let out = Session::default()
        .execute_one(
            "select s,count(*) from
        (values ({x:null}),({x:1}),({x:1}),(null)) t(s) group by s order by s",
        )
        .unwrap();
    assert_eq!(out.rows.len(), 3);
    assert_eq!(out.rows[0][1], Value::BigInt(2));
    assert_eq!(out.rows[1][0].to_string(), "{'x': NULL}");
    assert_eq!(out.rows[2][0], Value::Null);
}

#[test]
fn empty_destination() {
    assert!(
        Session::default()
            .execute_one("select {a:1}::struct")
            .is_err()
    );
    assert_eq!(row("select {}::struct,row()::struct"), ["{}", "{}"]);
}

#[test]
fn concat_tuples() {
    assert_eq!(
        row(
            "select struct_concat(row(1),row(2)),struct_concat(row(),row()),struct_concat(row(),{x:1})"
        ),
        ["(1, 2)", "{}", "{'x': 1}"]
    );
    assert!(
        Session::default()
            .execute_one("select struct_concat(row(1),{x:2})")
            .is_err()
    );
}

#[test]
fn quoted_keys() {
    assert_eq!(row("select {'a''b': 1}::varchar"), [r"{'a\'b': 1}"]);
}

#[test]
fn field_order() {
    for key in [
        "s['x']",
        "struct_extract(s,'x')",
        "struct_extract_at(s,1)",
        "r[1]",
        "{x:i}['x']",
    ] {
        let result=Session::default().execute_one(&format!("select i from (values (2,{{x:2}},row(2)),(1,{{x:1}},row(1))) t(i,s,r) order by {key}")).unwrap();
        assert_eq!(result.rows[0], [Value::Int(1)]);
    }
}

#[test]
fn alias_order() {
    assert!(
        Session::default()
            .execute_one("select {x:1} as s order by s.x")
            .is_err()
    );
    for key in ["(s).x", "s['x']", "struct_extract_at(s,1)"] {
        let result = Session::default()
            .execute_one(&format!(
                "select i, {{x:i}} as s from (values (2),(1)) t(i) order by {key}, i desc"
            ))
            .unwrap();
        assert_eq!(result.rows[0][0], Value::Int(1));
        assert_eq!(result.rows[0].len(), 2);
    }
}

#[test]
fn restart_preserves_nested_timestamp_defaults() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute("create table events(id int, s struct(times timestamp[]) default {times:[timestamp 'epoch',timestamp 'infinity']});
        insert into events(id) values (1)").unwrap();
    let mut db = db.restart().unwrap();
    db.execute_one("insert into events(id) values (2)").unwrap();
    let out = db
        .execute_one("select s, count(*) from events group by s")
        .unwrap();
    assert_eq!(out.rows.len(), 1);
    assert_eq!(
        out.rows[0][0].to_string(),
        "{'times': ['1970-01-01 00:00:00', infinity]}"
    );
    assert_eq!(out.rows[0][1], Value::BigInt(2));
}

#[test]
fn described_struct_defaults_are_reusable_sql() {
    let mut db = Session::default();
    db.execute(
        "set variable v = {label:'a''b', times:[timestamp 'epoch']};
        create table t(s struct(label varchar, times timestamp[]) default getvariable('v'),
        m struct(x int) default struct_update({x:1}, x:=2))",
    )
    .unwrap();
    let columns = db.execute_one("describe t").unwrap().rows;
    assert_eq!(
        row(&format!("select {}, {}", columns[0][4], columns[1][4])),
        [
            "{'label': 'a\\'b', 'times': ['1970-01-01 00:00:00']}",
            "{'x': 2}"
        ]
    );
}

#[test]
fn alias_sort_keys_see_computed_ranks() {
    for qualify in ["", "qualify r > 0"] {
        let sql = format!(
            "select [i,-i] as a, row_number() over(order by i) as r
            from (values(1),(2)) t(i) {qualify} order by a[r] limit 1"
        );
        assert_eq!(row(&sql), ["[2, -2]", "2"]);
    }
}

#[test]
fn distinct_sorts_fields_but_only_deduplicates_visible_columns() {
    let mut db = Session::default();
    let rows = db
        .execute_one("select distinct {x:i} as s from (values(2),(1),(2)) t(i) order by (s).x")
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0].to_string(), "{'x': 1}");
    let rows = db
        .execute_one(
            "select distinct i from (values(1,{x:1}),(1,{x:3}),(2,{x:2})) t(i,s) order by s.x",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [[Value::Int(1)], [Value::Int(2)]]);
}

#[test]
fn untyped_null_field_replays_in_described_default() {
    let mut db = Session::default();
    db.execute("set variable v={x:null}; create table t(s struct(x int) default getvariable('v'))")
        .unwrap();
    let sql = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    assert_eq!(row(&format!("select {sql}")), ["{'x': NULL}"]);
}

#[test]
fn described_remap_keeps_typed_null_default() {
    let mut db = Session::default();
    db.execute(
        "set variable n=null::varchar;
        create table t(s struct(x varchar) default
            remap_struct({a:1}, null::struct(x varchar),null,{x:getvariable('n')}))",
    )
    .unwrap();
    let sql = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    assert_eq!(row(&format!("select {sql}")), ["{'x': NULL}"]);
}

#[test]
fn typed_null_variable_keeps_schema_for_field_default() {
    let mut db = Session::default();
    db.execute("set variable n=null::struct(x int); create table t(x int default struct_extract(getvariable('n'),'x'))").unwrap();
    let sql = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    assert_eq!(
        row(&format!("select {sql}, typeof({sql})")),
        ["NULL", "INTEGER"]
    );
}

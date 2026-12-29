use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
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
fn nested_boolean_needle_widens_through_integer_to_double() {
    assert_eq!(
        row(
            "select struct_position(row([true], [2], [1::double]), [true]),
            struct_position(row([null::bool], [2], [null::double]), [null::bool])"
        ),
        ["3", "3"]
    );
}

#[test]
fn tuple_search_widens_boolean_elements_recursively() {
    assert_eq!(
        row("select struct_position(row([true]), [1]),
            struct_contains(row([0::bigint]), [false]),
            struct_position(row(8, {x:[true]}), {x:[1]}),
            struct_position(row([true]), [2]),
            struct_position(row([true]), [1::double])"),
        ["1", "true", "2", "NULL", "NULL"]
    );
}

#[test]
fn tuple_search_uses_logical_types_and_original_positions() {
    assert_eq!(
        row("select struct_contains((date '1970-01-02', 5), 1),
            struct_position(('1', 1::bigint, 1::int), 1::tinyint),
            struct_contains(row(1, true, 1.0), '1'),
            struct_position((1.5, 2), 2),
            struct_position(([1], 'a', [2, NULL]), [2::bigint, NULL]),
            struct_contains(row(1, 2), true), struct_position(row('a'), 'b')"),
        ["false", "2", "false", "2", "3", "true", "NULL"]
    );
}

#[test]
fn tuple_search_nulls_depend_on_operation_and_bound_type() {
    assert_eq!(
        row(
            "select struct_position((NULL::date, NULL::int, NULL::int), NULL::bigint),
            struct_contains(row(NULL::int), NULL::int),
            struct_position(row(NULL::date), NULL::int),
            struct_position(row(NULL), NULL), struct_contains(NULL, 1)"
        ),
        ["2", "NULL", "NULL", "1", "NULL"]
    );
    let result = Session::default()
        .execute_one(
            "select struct_contains(case when i=0 then NULL else row(i, i+1) end, i),
                struct_position(row(3, i), i) from range(2) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Value::Null, Value::Int(2)],
            vec![Value::Bool(true), Value::Int(2)]
        ]
    );
}

#[test]
fn tuple_search_rejects_non_tuples_and_wrong_arity_at_bind_time() {
    for expr in [
        "struct_contains({a: 1}, 1)",
        "struct_position(1, 1)",
        "struct_position(row(1))",
        "struct_contains(row(1), 1, 2)",
    ] {
        assert!(
            Session::default()
                .execute_one(&format!("select {expr} from range(0)"))
                .is_err(),
            "{expr}"
        );
    }
}

#[test]
fn tuple_position_default_keeps_typed_null_needle() {
    let mut db = Session::default();
    db.execute(
        "set variable v = null::date;
         create table t(p int default struct_position(row(null::int, null::date), getvariable('v')))",
    )
    .unwrap();
    let sql = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    assert_eq!(row(&format!("select {sql}")), ["2"]);
}

#[test]
fn tuple_search_defaults_replay_after_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(id int,
            hit boolean default struct_contains(row('a''b', 3), 'a''b'),
            pos int default struct_position(row('a', 2, 2), 2));
         insert into t(id) values (1)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    let columns = db.execute_one("describe t").unwrap().rows;
    assert_eq!(
        row(&format!("select {}, {}", columns[1][4], columns[2][4])),
        ["true", "2"]
    );
    db.execute_one("insert into t(id) values (2)").unwrap();
    assert_eq!(
        db.execute_one("select * from t order by id").unwrap().rows,
        [
            [Value::Int(1), Value::Bool(true), Value::Int(2)],
            [Value::Int(2), Value::Bool(true), Value::Int(2)]
        ]
    );
}

#[test]
fn boolean_needle_can_widen_through_integer_to_numeric() {
    assert_eq!(
        row("select struct_contains(row(1, 2::double), true),
             struct_position(row(2, 0.0), false)"),
        ["true", "2"]
    );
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
fn typed_null_variable_keeps_schema_for_field_default() {
    let mut db = Session::default();
    db.execute("set variable n=null::struct(x int); create table t(x int default struct_extract(getvariable('n'),'x'))").unwrap();
    let sql = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    assert_eq!(
        row(&format!("select {sql}, typeof({sql})")),
        ["NULL", "INTEGER"]
    );
}

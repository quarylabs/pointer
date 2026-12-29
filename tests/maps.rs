use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn ordered_typed_storage_and_atomic_insert() {
    let mut db = Session::default();
    db.execute_one("create table t(m map(int,varchar))")
        .unwrap();
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
    db.execute_one("insert into t values (map(['3','1'], [8,null])), (map()), (null)")
        .unwrap();
    assert!(
        db.execute_one("insert into t values (map([2],[3])), (map(['1','01'], [2,3]))")
            .is_err()
    );
    let out = db.execute_one("select m, typeof(m) from t").unwrap();
    assert_eq!(out.rows.len(), 3);
    let Value::Map(m) = &out.rows[0][0] else {
        panic!()
    };
    assert_eq!(
        m.entries(),
        &[
            (Value::Int(3), Value::Text("8".into())),
            (Value::Int(1), Value::Null)
        ]
    );
    assert_eq!(out.rows[0][1].to_string(), "MAP(INTEGER, VARCHAR)");
    assert_eq!(out.rows[1][0].to_string(), "{}");
    assert_eq!(out.rows[2][0], Value::Null);
}

#[test]
fn projections_preserve_order_and_nested_elements() {
    assert_eq!(
        row("select map_keys(m), map_values(m), map_values(m)[1]
             from (select map([3,1,2], ['x',null,'x']) as m) t"),
        ["[3, 1, 2]", "[x, NULL, x]", "x"]
    );
    assert_eq!(
        row("select map_keys(m), map_values(m)
             from (select map([[2,null],[1]], [map(),map([1],[2])]) as m) t"),
        ["[[2, NULL], [1]]", "[{}, {1=2}]"]
    );
}

#[test]
fn projections_distinguish_empty_and_null_maps() {
    assert_eq!(
        row(
            "select map_keys(null::map(text,bigint)), map_values(null::map(text,bigint)),
             typeof(map_keys(null::map(text,bigint))), typeof(map_values(null::map(text,bigint)))"
        ),
        ["NULL", "NULL", "VARCHAR[]", "BIGINT[]"]
    );
    assert_eq!(
        row("select map_keys(map()), map_values(map([],[])),
             map_keys(null), map_values(null),
             typeof(map_keys(null)), typeof(map_values(null))"),
        ["[]", "[]", "NULL", "NULL", r#""NULL"[]"#, r#""NULL"[]"#]
    );
    let mut db = Session::default();
    db.execute_one("create table t(m map(text,bigint))")
        .unwrap();
    db.execute_one("insert into t values (map()), (null), (map(['a'],[null]))")
        .unwrap();
    let out = db
        .execute_one(
            "select map_keys(m), map_values(m), typeof(map_keys(m)), typeof(map_values(m)) from t",
        )
        .unwrap();
    assert_eq!(out.rows.len(), 3);
    for (r, (keys, values)) in
        out.rows
            .iter()
            .zip([("[]", "[]"), ("NULL", "NULL"), ("[a]", "[NULL]")])
    {
        assert_eq!(
            r.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [keys, values, "VARCHAR[]", "BIGINT[]"]
        );
    }
}

#[test]
fn projections_require_one_map_at_bind_time() {
    for expr in [
        "map_keys(1)",
        "map_values([])",
        "map_keys()",
        "map_values(map(),map())",
        "map_keys(null::integer)",
    ] {
        let sql = format!("select {expr} where false");
        assert!(Session::default().execute_one(&sql).is_err(), "{expr}");
    }
}

#[test]
fn entries_use_field_positions_and_row_local_keys() {
    let mut db = Session::default();
    db.execute_one("create table t(xs struct(b int, a varchar)[])")
        .unwrap();
    db.execute_one("insert into t values ([(3,'a'),(2,null)]), ([(3,'b')]), ([]), (null)")
        .unwrap();
    let out = db
        .execute_one("select map_from_entries(xs) from t")
        .unwrap();
    assert_eq!(
        out.rows
            .iter()
            .map(|r| r[0].to_string())
            .collect::<Vec<_>>(),
        ["{3=a, 2=NULL}", "{3=b}", "{}", "NULL"]
    );
}

#[test]
fn nested_keys_values_and_null_lists() {
    assert_eq!(
        row(
            "select map([[2,null],[1]], [map(),map([1],[2])]),
             map_from_entries([({x:1},[3,4])]), map([],[]), map(null,[1]), map([1],null), map_from_entries(null)"
        ),
        [
            "{[2, NULL]={}, [1]={1=2}}",
            "{{'x': 1}=[3, 4]}",
            "{}",
            "NULL",
            "NULL",
            "NULL"
        ]
    );
}

#[test]
fn invalid_keys_and_shapes() {
    for (expr, reason) in [
        ("map([1], [])", "align"),
        ("map([null],[1])", "NULL"),
        ("map([1,1],[2,3])", "unique"),
        ("map([[1,null],[1,null]],[1,2])", "unique"),
        ("map([{a:1},{a:1}],[1,2])", "unique"),
        ("map_from_entries([(1,2),null])", "NULL"),
        ("map_from_entries([(1,2),(1,3)])", "unique"),
        ("map_from_entries([(1,2,3)])", "two fields"),
        ("map_from_entries([1])", "struct"),
        ("map(1,2)", "list"),
        ("map([1])", "arguments"),
    ] {
        let err = Session::default()
            .execute_one(&format!("select {expr}"))
            .err()
            .unwrap();
        assert!(err.to_string().contains(reason), "{expr}: {err}");
    }
}

#[test]
fn casts_and_order_sensitive_comparison() {
    assert_eq!(
        row("select try_cast(map(['1','01'],[1,2]) as map(int,int)),
             try_cast(map([1],['x']) as map(int,int)),
             map([1,2],[3,4]) = map([2,1],[4,3])"),
        ["NULL", "{1=NULL}", "false"]
    );
}

#[test]
fn grouping_uses_typed_ordered_entries() {
    let mut db = Session::default();
    db.execute_one("create table t(m map(int,int))").unwrap();
    db.execute_one("insert into t values (map([2,1],[3,null])), (map([1,2],[null,3])), (map_from_entries([(2,3),(1,null)]))").unwrap();
    let out = db
        .execute_one("select m, count(*) from t group by m order by m")
        .unwrap();
    assert_eq!(out.rows.len(), 2);
    assert_eq!(out.rows[0][0].to_string(), "{1=NULL, 2=3}");
    assert_eq!(out.rows[1][1].to_string(), "2");
}

#[test]
fn empty_ctas_preserves_shared_schema_to_depth_limit() {
    let mut db = Session::default();
    db.execute_one("create table t1(m map(int,int))").unwrap();
    // Each constructor uses a temporary list of the same depth as the result.
    for i in 1..64 {
        db.execute_one(&format!(
            "create table t{} as select map([m],[m]) as m from t{i}",
            i + 1
        ))
        .unwrap();
    }
    assert!(db.execute_one("select map([m],[m]) from t64").is_err());
}

#[test]
fn typed_null_map_default_keeps_schema() {
    let mut db = Session::default();
    db.execute("set variable n=null::map(int,varchar); create table t(m map(int,varchar) default getvariable('n'))").unwrap();
    let sql = db.execute_one("describe t").unwrap().rows[0][4].to_string();
    assert_eq!(
        row(&format!("select {sql}, typeof({sql})")),
        ["NULL", "MAP(INTEGER, VARCHAR)"]
    );
}

#[test]
fn map_defaults_survive_restart_and_render_as_sql() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "set variable v = map(['a''b'], [timestamp 'epoch']);
        create table t(id int, m map(varchar,timestamp) default getvariable('v'),
        n map(int,int) default map_from_entries([(1,2)]), p map(int,int) default map([3],[4]));
        insert into t(id) values (1)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    let columns = db.execute_one("describe t").unwrap().rows;
    let defaults = row(&format!(
        "select {}, {}, {}",
        columns[1][4], columns[2][4], columns[3][4]
    ));
    assert_eq!(
        defaults,
        ["{'a\\'b'='1970-01-01 00:00:00'}", "{1=2}", "{3=4}"]
    );
    db.execute_one("insert into t(id) values (2)").unwrap();
    let out = db.execute_one("select m,n,p from t order by id").unwrap();
    assert_eq!(out.rows[0], out.rows[1]);
}

#[test]
fn quote_delimiters_in_map_text() {
    assert_eq!(
        row(
            "select map(['a=b'],['c'])::varchar, map(['a'],['b=c'])::varchar, map(['{}'],['(a:b)'])"
        ),
        ["{'a=b'=c}", "{a='b=c'}", "{'{}'='(a:b)'}"]
    );
}

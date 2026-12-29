use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn named_extraction_preserves_null_map_types() {
    assert_eq!(
        row("select typeof(map_extract(null::map(text,bigint),'a')),
             typeof(map_extract_value(null::map(text,bigint),'a')),
             typeof(map_extract(null,'a')), typeof(map_extract_value(null,'a'))"),
        ["BIGINT[]", "BIGINT", r#""NULL"[]"#, r#""NULL""#]
    );
    assert_eq!(
        row("select map_extract(null,1), map_extract_value(null,1),
             map_extract(null::map(int,bigint),null), map_extract(map(null,null),null)"),
        ["NULL"; 4]
    );
}

#[test]
fn named_extraction_distinguishes_null_matches_from_misses() {
    assert_eq!(
        row(
            "select map_extract(m,'01'), map_extract(m,2), map_extract(m,3),
             map_extract(m,null), map_extract(map(),1),
             map_extract_value(m,1), map_extract_value(m,2),
             map_extract_value(m,3), map_extract_value(m,null)
             from (select map([1,2],[42,null]) as m) t"
        ),
        [
            "[42]", "[NULL]", "[]", "[]", "[]", "42", "NULL", "NULL", "NULL"
        ]
    );
    assert_eq!(
        row(
            "select map_extract(map([[1,null]],[[42]]),[1::bigint,null]),
             map_extract_value(map([[1,null]],[[42]]),[1::bigint,null])"
        ),
        ["[[42]]", "[42]"]
    );
    for sql in [
        "select map_extract()",
        "select map_extract_value(map())",
        "select map_extract(map(),1,2)",
        "select map_extract_value([1],1)",
        "select map_extract(map([1],[42]),[1])",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn subscript_uses_keys_not_positions() {
    assert_eq!(
        row("select (map(['k'],[42]))['k'], map(['k'],[42])['K'],
             map([2,0,-1],[7,8,9])[0], map([2,0,-1],[7,8,9])[-1],
             map_from_entries([(1,'a'),(2,'b')])[2]"),
        ["42", "NULL", "8", "9", "b"]
    );
    assert_eq!(
        row("select map([1],[42])[null], map([1],[null])[1], map()[1],
             typeof(map([1],[42])[2]), typeof((null::map(int,varchar))[2])"),
        ["NULL", "NULL", "NULL", "INTEGER", "VARCHAR"]
    );
}

#[test]
fn subscript_promotes_keys_without_rounding_the_needle() {
    assert_eq!(
        row("select map([1],[42])['01'], map([1::tinyint],[42])[999],
             map([1],[42])[1.2], map([true],[42])[2], map([1],[42])[true],
             map([9007199254740993],[1])[9007199254740992]"),
        ["42", "NULL", "NULL", "NULL", "42", "NULL"]
    );
    for sql in [
        "select map([1],[42])['x']",
        "select map(['k'],[42])[1]",
        "select map([1],[42])['1'::varchar]",
        "select map([1],[42])[[1]]",
        "select map([1],[42])[1:2]",
        "select list_extract(map([1],[42]),1)",
        "select map([16777216,16777217],[1,2])[16777216::float]",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn fitting_literal_keeps_uhugeint_keys_exact() {
    assert_eq!(
        row("select map([9007199254740993::uhugeint],[42])[9007199254740992],
             map([9007199254740993::uhugeint,9007199254740992::uhugeint],[42,43])[9007199254740992]"),
        ["NULL", "43"]
    );
}

#[test]
fn subscript_preserves_nested_key_and_value_types() {
    assert_eq!(
        row("select map([[1,null]],[42])[[1::bigint,null]],
             map([{'x':true}],[42])[{'x':1}],
             map([map([1,2],[3,4])],[42])[map([2,1],[4,3])],
             map([map([true],[null])],[42])[map([1],[null])],
             map(['a'],[map([2],[[5,6]])])['a'][2][1],
             map(['k'],[{'a': [1,2]}])['k']['a'][2]"),
        ["42", "42", "NULL", "42", "5", "2"]
    );
}

#[test]
fn stored_map_and_subscript_default_survive_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(m map(int,int), k bigint, d int default (map(['k'],[42]))['k']);
        insert into t(m,k) values (map([2,1],[3,4]),1), (map(),1), (null,2), (map([1],[2]),null)",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    let default = db.execute_one("describe t").unwrap().rows[2][4].to_string();
    assert_eq!(row(&format!("select {default}")), ["42"]);
    let out = db.execute_one("select m[k],d from t").unwrap();
    assert_eq!(out.rows[0], [Value::Int(4), Value::Int(42)]);
    assert_eq!(out.rows[1..], vec![vec![Value::Null, Value::Int(42)]; 3]);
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

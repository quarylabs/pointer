use pointer::{Session, Value};

fn row(sql: &str) -> Vec<String> {
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows.len(), 1);
    out.rows[0].iter().map(ToString::to_string).collect()
}

#[test]
fn histogram_counts_per_group_and_skips_nulls() {
    let out = Session::default()
        .execute_one(
            "select g, histogram(i), histogram(distinct i), count(i)
         from (values (1,2),(2,null),(1,1),(3,2),(1,2),(1,null),(4,null)) t(g,i)
         group by g order by all",
        )
        .unwrap();
    let Value::Map(m) = &out.rows[0][1] else {
        panic!("expected a native MAP")
    };
    assert_eq!(
        m.entries(),
        &[
            (Value::Int(1), Value::UBigInt(1)),
            (Value::Int(2), Value::UBigInt(2)),
        ]
    );
    assert_eq!(out.rows[0][2].to_string(), "{1=1, 2=1}");
    assert_eq!(out.rows[0][3], Value::BigInt(3));
    assert_eq!(out.rows[1][1], Value::Null);
    assert_eq!(out.rows[2][1].to_string(), "{2=1}");
    assert_eq!(out.rows[3][1], Value::Null);
    assert_eq!(row("select histogram(i) from range(0) t(i)"), ["NULL"]);
}

#[test]
fn histogram_sorts_coerced_and_nested_keys() {
    assert_eq!(
        row("select histogram(i) from (values (1),(1.0::double),(2)) t(i)"),
        ["{1.0=2, 2.0=1}"]
    );
    assert_eq!(
        row("select histogram(k) from (values (map([2],[1])),(map([1],[2])),(map([2],[1]))) t(k)"),
        ["{{1=2}=1, {2=1}=2}"]
    );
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

#[test]
fn histogram_uses_inclusive_sorted_bounds_and_sparse_overflow() {
    let out = Session::default()
        .execute_one(
            "select histogram(i, [30, 10, 20, 10]), histogram(distinct i, [10,20]),
                histogram(i, []), histogram(i::double, [10,20])
         from (values (null),(-1),(10),(11),(20),(20),(31)) t(i)",
        )
        .unwrap();
    let Value::Map(m) = &out.rows[0][0] else {
        panic!("expected a MAP")
    };
    assert_eq!(
        m.entries(),
        &[
            (Value::Int(10), Value::UBigInt(2)),
            (Value::Int(20), Value::UBigInt(3)),
            (Value::Int(30), Value::UBigInt(0)),
            (Value::Int(i32::MAX), Value::UBigInt(1)),
        ]
    );
    assert_eq!(out.rows[0][1].to_string(), "{10=2, 20=2, 2147483647=1}");
    assert_eq!(out.rows[0][2].to_string(), "{2147483647=6}");
    assert_eq!(out.rows[0][3].to_string(), "{10.0=2, 20.0=3, inf=1}");
}

#[test]
fn histogram_boundaries_are_local_to_the_first_non_null_row_per_group() {
    let out = Session::default()
        .execute_one(
            "select g, histogram(x,b), histogram(distinct x,b) from
        (values (1,null,[1]),(2,null,null),(1,4,[5]),(3,2,[2]),(1,6,[10]),
                (3,2,[2]),(3,2,[3]),(4,null,[5])) t(g,x,b) group by g order by g",
        )
        .unwrap();
    assert_eq!(out.rows[0][1].to_string(), "{5=1, 2147483647=1}");
    assert_eq!(out.rows[1][1], Value::Null);
    assert_eq!(out.rows[2][1].to_string(), "{2=3}");
    assert_eq!(out.rows[2][2].to_string(), "{2=2}");
    assert_eq!(out.rows[3][1], Value::Null);
    assert_eq!(row("select histogram(i,[0]) from range(0) t(i)"), ["NULL"]);
}

#[test]
fn histogram_promotes_and_compares_exact_keys() {
    assert_eq!(
        row("select histogram(x, [9007199254740992::bigint]) from
            (values (9007199254740992::bigint),(9007199254740993::bigint)) t(x)"),
        ["{9007199254740992=1, 9223372036854775807=1}"]
    );
    assert_eq!(
        row("select histogram(x,[0.1,0.25,1.5]) from
            (values (0.10::decimal(4,2)),(0.30),(0.25),(-5.00),(99.99),(null)) t(x)"),
        ["{0.10=2, 0.25=1, 1.50=1, 99.99=1}"]
    );
    assert_eq!(
        row("select histogram(1,[0.5,1.5]),histogram(true,[0,1]),histogram(1::tinyint,[])"),
        ["{0.5=0, 1.5=1}", "{0=0, 1=1}", "{127=1}"]
    );
    assert_eq!(
        row("select histogram('z',['a']),histogram([3],[[1]]),histogram(true,[])"),
        ["{a=0, ''=1}", "{[1]=0, []=1}", "{}"]
    );
}

#[test]
fn histogram_rejects_null_incompatible_and_colliding_bounds() {
    for sql in [
        "select histogram(1, [null, 2])",
        "select histogram(1, null::int[])",
        "select histogram(1, 2)",
        "select histogram(1, []::date[]) from range(0)",
        "select histogram([1], [1])",
        "select histogram('z', ['', 'a'])",
        "select histogram(1, [2], [3])",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn distinct_histogram_shares_repeated_boundaries() {
    assert_eq!(
        row(
            "select histogram(distinct i, [19999,39999,59999,79999,99999,
            119999,139999,159999,179999,199999]) from range(200000) t(i)"
        ),
        [
            "{19999=20000, 39999=20000, 59999=20000, 79999=20000, 99999=20000, 119999=20000, 139999=20000, 159999=20000, 179999=20000, 199999=20000}"
        ]
    );
}

#[test]
fn histogram_null_bounds_are_binder_errors_on_first_live_input() {
    let mut db = Session::default();
    db.execute("create table obs(n bigint); insert into obs values (0),(20)")
        .unwrap();
    for (bounds, detail) in [
        ("[10, 20, NULL]", "Histogram bin entry cannot be NULL"),
        ("NULL::BIGINT[]", "Histogram bin list cannot be NULL"),
        ("NULL", "Histogram bin list cannot be NULL"),
    ] {
        let sql = format!("select histogram(n, {bounds}) from obs");
        let err = db.execute_one_detailed(&sql).unwrap_err();
        assert!(matches!(err, pointer::Error::Binder(s) if s == detail));
        assert_eq!(err.to_string(), format!("Binder Error: {detail}"));
        assert!(err.numeric_diagnostic().is_none());
        assert_eq!(
            db.execute_one(&format!("{sql} where false")).unwrap().rows,
            [vec![Value::Null]]
        );
        assert_eq!(
            row(&format!("select histogram(null::bigint, {bounds})")),
            ["NULL"]
        );
        db.execute_one(&format!("prepare p as {sql}")).unwrap();
        assert!(
            matches!(db.execute_one_detailed("execute p"), Err(pointer::Error::Binder(s)) if s == detail)
        );
    }
    assert_eq!(
        row("select histogram(i,b) from (values (null,null),(1,[1]),(2,[null]),(3,null)) t(i,b)"),
        ["{1=1, 2147483647=2}"]
    );
    assert!(matches!(
        db.execute_one_detailed(
            "select g,histogram(i,b) from (values (1,1,[1]),(2,2,null)) t(g,i,b) group by g"
        ),
        Err(pointer::Error::Binder("Histogram bin list cannot be NULL"))
    ));
    assert_eq!(row("select histogram(i,null) from range(0) t(i)"), ["NULL"]);
}

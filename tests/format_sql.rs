use pointer::{Session, Value};

fn check(input: &str, config: &str, expected: &str) {
    let query = format!("select duckdb_format_sql($sql${input}$sql${config})");
    let result = Session::default().execute_one(&query).unwrap();
    assert_eq!(result.rows, [vec![Value::Text(expected.into())]], "{query}");
}

#[test]
fn clauses_and_parameters() {
    check(
        "select a,b from users u left outer join orders o on o.id=u.id where a between 1 and 2 or b=$select order by a desc",
        "",
        "SELECT a, b\nFROM users u\nLEFT OUTER JOIN orders o ON o.id = u.id\nWHERE a BETWEEN 1 AND 2 OR b = $select\nORDER BY a DESC",
    );
    check(
        "Select $WHEN, $MiXeD, $2 FROM t",
        ", config => map {'KEYWORD_CASE':'Lower','indent_size':2,'inline_threshold':0}",
        "select\n  $WHEN,\n  $MiXeD,\n  $2\nfrom\n  t",
    );
    check(
        "SeLect $x;\n\nselect 2",
        ", map {'keyword_case':'preserve'}",
        "SeLect $x;\n\nselect 2",
    );
    check("select 1 -- hi\nfrom t", "", "SELECT 1 -- hi\nFROM t");
}

#[test]
fn quoted_spans_survive_expansion() {
    for span in [
        "'a''b\n    c, (d)'",
        "\"a\"\"b\n    c, (d)\"",
        "`a``b\n    c, (d)`",
        "$data$CASE WHEN x THEN f(a,b) ELSE 3 END\n    z$data$",
        "$$()\n    ,$$",
    ] {
        check(
            &format!("select {span}"),
            ", map {'inline_threshold':'8'}",
            &format!("SELECT {span}"),
        );
    }
    check(
        "create table `a(b`(`x``y,z` int, d decimal(6,2))",
        "",
        "CREATE TABLE `a(b`(\n    `x``y,z` int,\n    d decimal(6, 2)\n)",
    );
    check(
        "select case when $end then 1 else 0 end as v",
        ", map {'inline_threshold':'12'}",
        "SELECT CASE\n           WHEN $end THEN 1\n           ELSE 0\n       END AS v",
    );
    check(
        "select 1 where id in (1,2,3,4,5)",
        ", map {'inline_threshold':'12'}",
        "SELECT 1\nWHERE id IN (\n    1,\n    2,\n    3,\n    4,\n    5)",
    );
}

#[test]
fn partial_input_is_not_parsed_or_executed() {
    for (sql, expected) in [
        ("  ", "  "),
        ("select 'unfinished", "SELECT 'unfinished"),
        ("select $tag$incomplete", "SELECT $tag$incomplete"),
        ("select (a, b, /* oops", "SELECT (a, b, /* oops"),
        ("select \"open", "SELECT \"open"),
        ("drop table missing", "DROP TABLE missing"),
    ] {
        check(sql, "", expected)
    }
}

#[test]
fn column_inputs_nulls_and_invalid_options() {
    let mut session = Session::default();
    let out = session
        .execute_one("select duckdb_format_sql(s) from (values ('select 4'), (null)) t(s)")
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Value::Text("SELECT 4".into())], vec![Value::Null]]
    );
    for (key, value, message) in [
        ("keyword_case", "random", "keyword_case must be"),
        ("bad", "1", "unknown config key 'bad'"),
        ("indent_size", "x", "stoull"),
        ("indent_size", "999999999", "size limit"),
    ] {
        let sql = format!("select duckdb_format_sql('select 2',map {{'{key}':'{value}'}})");
        assert!(session.execute_one(&sql).unwrap_err().contains(message));
    }
    assert!(session.execute_one("select duckdb_format_sql(42)").is_err());
}

#[test]
fn query_source_reads_one_query_with_registered_parameters() {
    let mut session = Session::default();
    let result=session.execute_one("select \"a`b\" from query(duckdb_format_sql('select 41 as `a``b` -- example\nfrom range(2)'))").unwrap();
    assert_eq!(result.rows, [vec![Value::Int(41)], vec![Value::Int(41)]]);
    session.execute_one(r#"prepare p as select $"1", * from query(duckdb_format_sql('select $1::integer as n'))"#).unwrap();
    assert_eq!(
        session.execute_one(r#"execute p("1" := 17)"#).unwrap().rows,
        [vec![Value::Int(17), Value::Int(17)]]
    );
    for sql in [
        "from query('select 1;select 2')",
        "from query('create table t(i int)')",
        "from query(getvariable('x'))",
        "prepare q as from query('select $hidden')",
    ] {
        assert!(session.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn adjacent_backticks_start_a_quoted_token() {
    check("select 1 as`a    b`", "", "SELECT 1 AS `a    b`");
    check("select a`z     x` from t", "", "SELECT a `z     x`\nFROM t");
}

#[test]
fn query_source_normalizes_positional_slots() {
    let mut session = Session::default();
    session
        .execute_one("prepare p as select $1, * from query('select $01')")
        .unwrap();
    assert_eq!(
        session.execute_one("execute p(42)").unwrap().rows,
        [vec![Value::Int(42), Value::Int(42)]]
    );
}

#[test]
fn formatter_propagates_volatile_inputs() {
    let mut session = Session::default();
    let err = session
        .execute_one("select duckdb_format_sql(concat('select ', random())) as x, row_number() over () from range(1) qualify x is not null")
        .unwrap_err();
    assert!(err.contains("side effects"), "{err}");
}

#[test]
fn query_source_uses_statement_division_mode() {
    let mut session = Session::default();
    let sql = "from query(concat('select ', 3 / 2, ', ', 3.0 / 2))";
    assert_eq!(
        session.execute_one(sql).unwrap().rows,
        [vec![Value::Real(1.5), Value::Real(1.5)]]
    );
    session.execute_one("set integer_division=true").unwrap();
    assert_eq!(
        session.execute_one(sql).unwrap().rows,
        [vec![Value::Int(1), Value::Real(1.5)]]
    );
}

#[test]
fn nested_query_sources_bind_division_at_execution_or_prepare() {
    let mut session = Session::default();
    let nested = "from query('from query(concat(''select '', 3 / 2))')";
    session.execute_one("set integer_division=true").unwrap();
    assert_eq!(
        session.execute_one(nested).unwrap().rows,
        [vec![Value::Int(1)]]
    );
    assert_eq!(
        session
            .execute_one("from query(concat('select 10 as x',3/2))")
            .unwrap()
            .names,
        ["x1"]
    );
    session
        .execute_one("prepare p as select * from query(concat('select 10 as x',3/2))")
        .unwrap();
    session.execute_one("reset integer_division").unwrap();
    assert_eq!(session.execute_one("execute p").unwrap().names, ["x1"]);
    assert_eq!(
        session.execute_one(nested).unwrap().rows,
        [vec![Value::Real(1.5)]]
    );
}

#[test]
fn unsupported_scalar_source_rejects_batch_before_writes() {
    let mut session = Session::default();
    session.execute_one("create table t(i int)").unwrap();
    let result = session.execute(
        "insert into t values (1); set variable foo = 1 + (select * from query('select 42'))",
    );
    assert!(result.is_err());
    assert!(session.execute_one("from t").unwrap().rows.is_empty());
}

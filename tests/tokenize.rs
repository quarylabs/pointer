use pointer::{Session, Value, Value::Int};

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn check(sql: &str, expected: &[(i32, &str, &str)]) {
    let out = Session::default()
        .execute_one(&format!("from sql_tokenize($input${sql}$input$)"))
        .unwrap();
    assert_eq!(out.names, ["start", "token_type", "word"]);
    assert_eq!(out.rows.len(), expected.len());
    for (row, &(start, kind, word)) in out.rows.iter().zip(expected) {
        assert_eq!(row, &[Int(start), text(kind), text(word)]);
        assert!(sql[start as usize..].starts_with(word));
    }
}

#[test]
fn source_bytes_and_context() {
    check(
        r#"select π, t."é", sum(x) from foo t;"#,
        &[
            (0, "KEYWORD", "select"),
            (7, "COLUMN_NAME", "π"),
            (9, "OPERATOR", ","),
            (11, "TABLE_NAME", "t"),
            (12, "OPERATOR", "."),
            (13, "COLUMN_NAME", "\"é\""),
            (17, "OPERATOR", ","),
            (19, "SCALAR_FUNCTION", "sum"),
            (22, "OPERATOR", "("),
            (23, "COLUMN_NAME", "x"),
            (24, "OPERATOR", ")"),
            (26, "KEYWORD", "from"),
            (31, "TABLE_NAME", "foo"),
            (35, "IDENTIFIER", "t"),
            (36, "TERMINATOR", ";"),
        ],
    );
    check(
        "select 'a''b', \"a\"\"b\", 1.2e-3",
        &[
            (0, "KEYWORD", "select"),
            (7, "STRING_LITERAL", "'a''b'"),
            (13, "OPERATOR", ","),
            (15, "COLUMN_NAME", "\"a\"\"b\""),
            (21, "OPERATOR", ","),
            (23, "NUMBER_LITERAL", "1.2e-3"),
        ],
    );
}

#[test]
fn comments_and_operator_runs() {
    check(
        ":@ :=*",
        &[
            (0, "OPERATOR", ":"),
            (1, "OPERATOR", "@"),
            (3, "OPERATOR", ":=*"),
        ],
    );
    check(
        "1+--hi\n2 !+-4 **-3 x::T := [:-1] /*a/*b*/c*/",
        &[
            (0, "NUMBER_LITERAL", "1"),
            (1, "OPERATOR", "+"),
            (2, "COMMENT", "--hi\n"),
            (7, "NUMBER_LITERAL", "2"),
            (9, "OPERATOR", "!+-"),
            (12, "NUMBER_LITERAL", "4"),
            (14, "OPERATOR", "**"),
            (16, "OPERATOR", "-"),
            (17, "NUMBER_LITERAL", "3"),
            (19, "IDENTIFIER", "x"),
            (20, "OPERATOR", "::"),
            (22, "IDENTIFIER", "T"),
            (24, "OPERATOR", ":="),
            (27, "OPERATOR", "["),
            (28, "OPERATOR", ":"),
            (29, "OPERATOR", "-"),
            (30, "NUMBER_LITERAL", "1"),
            (31, "OPERATOR", "]"),
            (33, "COMMENT", "/*a/*b*/c*/"),
        ],
    );
}

#[test]
fn unfinished_input_does_not_need_to_parse() {
    check(
        "select x::json from",
        &[
            (0, "KEYWORD", "select"),
            (7, "COLUMN_NAME", "x"),
            (8, "OPERATOR", "::"),
            (10, "TYPE_NAME", "json"),
            (15, "KEYWORD", "from"),
        ],
    );
    for (token, kind) in [
        ("'path", "STRING_LITERAL"),
        ("'path'", "TABLE_NAME"),
        ("$tag$open", "STRING_LITERAL"),
        ("\"name", "IDENTIFIER"),
        ("/* nested /* */", "COMMENT"),
    ] {
        check(
            &format!("from {token}"),
            &[(0, "KEYWORD", "from"), (5, kind, token)],
        );
    }
    check("   ", &[]);
    check(
        "select $$a;b$$",
        &[(0, "KEYWORD", "select"), (7, "STRING_LITERAL", "$$a;b$$")],
    );
}

#[test]
fn outer_dollar_strings_and_table_binding() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select $$a;'b$$, $tag$x$$y$tag$")
            .unwrap()
            .rows,
        [vec![text("a;'b"), text("x$$y")]]
    );
    assert!(db.execute_one("select $tag$open").is_err());
    let result = db
        .execute_one(
            "select t.w, t.i from sql_tokenize(concat('select ', 'abc')) as t(i,k,w)
         where k='COLUMN_NAME'",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![text("abc"), Int(7)]]);
    for arg in ["", "NULL", "42", "'a','b'", "col"] {
        assert!(
            db.execute_one(&format!("from sql_tokenize({arg})"))
                .is_err()
        );
    }
    db.execute_one(&format!("from sql_tokenize('select {}')", "(".repeat(500)))
        .unwrap();
}

#[test]
fn numeric_context_uses_sql_syntax_not_float_parsing() {
    check(
        "select nan, 1_000 from items",
        &[
            (0, "KEYWORD", "select"),
            (7, "COLUMN_NAME", "nan"),
            (10, "OPERATOR", ","),
            (12, "NUMBER_LITERAL", "1_000"),
            (18, "KEYWORD", "from"),
            (23, "TABLE_NAME", "items"),
        ],
    );
    check(
        "select 1.2.3 from x",
        &[
            (0, "KEYWORD", "select"),
            (7, "NUMBER_LITERAL", "1.2.3"),
            (13, "KEYWORD", "from"),
            (18, "IDENTIFIER", "x"),
        ],
    );
}

#[test]
fn unicode_markers_match_exactly_only_at_token_boundaries() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select $🦆$du ck$🦆$ = $🦆$du　ck$🦆$, $a🦆2$';--$🦆$/*$a🦆2$,
         $é$$é$, $ü$x　x$ü$, '$🦆$', $$a$🦆$b$$ /* outer /* $🦆$ */ comment */",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Value::Bool(false),
            text("';--$🦆$/*"),
            text(""),
            text("x　x"),
            text("$🦆$"),
            text("a$🦆$b")
        ]]
    );
    for sql in [
        "select 1 /* outer /* $🦆$ */",
        "select $A🦆$x$a🦆$",
        "select $🦆$open",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    check(
        "select $🦆$a;$🦆$,1",
        &[
            (0, "KEYWORD", "select"),
            (7, "STRING_LITERAL", "$🦆$a;$🦆$"),
            (21, "OPERATOR", ","),
            (22, "NUMBER_LITERAL", "1"),
        ],
    );
}

#[test]
fn division_before_block_comments() {
    let mut db = Session::default();
    let out = db
        .execute_one("select 8//**/2, 9///**/2, 9//2, '8//**/2', $$//**/$$")
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Value::Real(4.0),
            Int(4),
            Int(4),
            text("8//**/2"),
            text("//**/")
        ]]
    );
    assert!(db.execute_one("select 8//* unfinished").is_err());
    check(
        "select 8//**/2",
        &[
            (0, "KEYWORD", "select"),
            (7, "NUMBER_LITERAL", "8"),
            (8, "OPERATOR", "/"),
            (9, "COMMENT", "/**/"),
            (13, "NUMBER_LITERAL", "2"),
        ],
    );
}

#[test]
fn carriage_return_ends_line_comment_before_nested_comment() {
    for comment in ["", "/* outer /* inner */ end */"] {
        let sql = format!("select 1 -- text\r + 4 {comment} + 2\n");
        assert_eq!(
            Session::default().execute_one(&sql).unwrap().rows,
            [vec![Int(7)]]
        );
    }
}

#[test]
fn tokenizer_rejects_subqueries_even_in_skipped_ctas() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    for prefix in ["", "create table if not exists t as "] {
        let sql = format!("{prefix}select * from sql_tokenize((select 'select 1'))");
        assert_eq!(
            db.execute_one(&sql).err().as_deref(),
            Some("Table function cannot contain subqueries")
        );
    }
    db.execute_one("select (select 1) from sql_tokenize('select')")
        .unwrap();
}

#[test]
fn skipped_ctas_checks_tokenizer_arguments_without_replacing_target() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (9)")
        .unwrap();
    let invalid = "cast(cast('bad' as int) as varchar)";
    for arg in [invalid, "NULL", "42"] {
        let sql = format!("create table if not exists t as select * from sql_tokenize({arg})");
        assert!(db.execute_one(&sql).is_err(), "{sql}");
    }
    let empty = format!("select 1 in (select start from sql_tokenize({invalid}) limit 0)");
    assert!(db.execute_one(&empty).is_err());
    db.execute_one("create table if not exists t as select * from sql_tokenize('select 1')")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(9)]]
    );
}

#[test]
fn backticks_end_words_and_shield_comment_markers() {
    let sql = "select 1 AS`a/*b*/`, 2 AS`c/*`";
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.names, ["a/*b*/", "c/*"]);
    check(
        "select 1 AS`a/*b*/`",
        &[
            (0, "KEYWORD", "select"),
            (7, "NUMBER_LITERAL", "1"),
            (9, "KEYWORD", "AS"),
            (11, "IDENTIFIER", "`a/*b*/`"),
        ],
    );
}

#[test]
fn numeric_separators_only_normalize_in_executable_spans() {
    let sql = "select 1_2, $🦆$3_4$🦆$, 5_6/* 7_8 */+9_0";
    let out = Session::default().execute_one(sql).unwrap();
    assert_eq!(out.rows, [vec![Int(12), text("3_4"), Int(146)]]);
    check(
        sql,
        &[
            (0, "KEYWORD", "select"),
            (7, "NUMBER_LITERAL", "1_2"),
            (10, "OPERATOR", ","),
            (12, "STRING_LITERAL", "$🦆$3_4$🦆$"),
            (27, "OPERATOR", ","),
            (29, "NUMBER_LITERAL", "5_6"),
            (32, "COMMENT", "/* 7_8 */"),
            (41, "OPERATOR", "+"),
            (42, "NUMBER_LITERAL", "9_0"),
        ],
    );
}

#[test]
fn peg_checker_tokenizes_without_parsing_or_running_the_input() {
    let mut db = Session::default();
    db.execute_one("create table kept(i int)").unwrap();
    for sql in [
        "",
        "select 8//**/2; select 1 /* outer /* inner */ rest */ + 2;",
        "select 1/**//* second */+2; -- /*",
        "select 1 +",
        "select * from missing",
        "insert into kept values (1); drop table kept;",
        "select '/*', \"/*\", $tag$/*$tag$",
        "select $tag$unfinished /*",
        r"select a\$tag$/*$tag$",
        "select\u{2002}E'x\\''",
    ] {
        let out = db
            .execute_one(&format!("CALL check_peg_parser($input${sql}$input$)"))
            .unwrap();
        assert_eq!(out.names, ["success"]);
        assert!(out.rows.is_empty());
    }
    assert!(db.execute_one("select 1 +").is_err());
    assert!(db.execute_one("from kept").unwrap().rows.is_empty());
    let out = db
        .execute_one(
            "select check_peg_parser.success from check_peg_parser(concat('select ', '1'))",
        )
        .unwrap();
    assert_eq!(out.names, ["success"]);
    assert!(out.rows.is_empty());
}

#[test]
fn peg_checker_rejects_lexical_and_argument_errors() {
    let mut db = Session::default();
    for (sql, message) in [
        ("select 1 /* /* */", "unterminated /* comment"),
        ("select 8//*", "unterminated /* comment"),
        ("select 1 -- /*\r/*", "unterminated /* comment"),
        ("select 'a''", "unterminated string literal"),
        ("select E'x\\'", "unterminated string literal"),
        ("select\"a", "unterminated quoted identifier"),
        ("select`a", "unterminated quoted identifier"),
    ] {
        let err = db
            .execute_one(&format!("call check_peg_parser($input${sql}$input$)"))
            .unwrap_err();
        assert!(err.contains(message), "{sql}: {err}");
    }
    for sql in [
        "call check_peg_parser(NULL)",
        "call check_peg_parser(1)",
        "call check_peg_parser()",
        "call check_peg_parser('a', 'b')",
        "from check_peg_parser('/*')",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn unicode_space_pass_precedes_comment_handling() {
    let mut db = Session::default();
    let err = db
        .execute_one("call check_peg_parser($w$/* ' */ select\u{a0}E'x\\''$w$)")
        .unwrap_err();
    assert!(err.contains("unterminated string literal"));
}

#[test]
fn skipped_ctas_still_binds_checker_input() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    let err = db
        .execute_one("create table if not exists t as from check_peg_parser('/*')")
        .unwrap_err();
    assert!(err.contains("unterminated /* comment"));
}

#[test]
fn checker_arguments_cannot_contain_subqueries() {
    for form in ["call", "from"] {
        let err = Session::default()
            .execute_one(&format!(
                "{form} check_peg_parser(if(1 in (select 1),'select 1','/*'))"
            ))
            .unwrap_err();
        assert!(err.contains("cannot contain subqueries"));
    }
}

#[test]
fn unicode_space_pass_allows_overlapping_dollar_tags() {
    let mut db = Session::default();
    for tag in ["$$$", "$a$a$", "$a$$a$"] {
        db.execute_one(&format!(
            "call check_peg_parser($w$select foo{tag}, x\u{a0}E'it\\'s'$w$)"
        ))
        .unwrap();
    }
    assert!(
        db.execute_one("call check_peg_parser($w$select foo$$$\u{a0}E'it\\'s'$w$)")
            .is_err()
    );
}

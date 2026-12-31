use pointer::{Session, Value};

fn rows(db: &mut Session, sql: &str) -> Vec<Vec<String>> {
    db.execute_one(sql)
        .unwrap()
        .rows
        .into_iter()
        .map(|r| r.iter().map(Value::to_string).collect())
        .collect()
}

#[test]
fn conditional_subqueries_observe_settings_in_batch_order() {
    let mut db = Session::default();
    let results = db
        .execute(
            "SET default_collation=nocase;
         SELECT CASE 'A' WHEN 'a' THEN 1 IN (SELECT 1) ELSE false END;
         RESET default_collation;
         SELECT IF('A'='a', 1 IN (SELECT 1), false)",
        )
        .unwrap();
    assert_eq!(results[1].rows, [[Value::Bool(true)]]);
    assert_eq!(results[3].rows, [[Value::Bool(false)]]);
}

#[test]
fn defaults_follow_database_and_session_scope_without_leaking() {
    let mut db = Session::default();
    let mut other = db.connect();
    let probe = "SELECT current_setting('default_collation'), 'A'='a', 'É'='E'";
    assert_eq!(rows(&mut db, probe), [["", "false", "false"]]);
    db.execute("SET default_collation='NOCASE'; SET SESSION default_collation TO noaccent")
        .unwrap();
    assert_eq!(rows(&mut db, probe), [["noaccent", "false", "true"]]);
    assert_eq!(rows(&mut other, probe), [["NOCASE", "true", "false"]]);
    other
        .execute_one("SET GLOBAL default_collation=nocase.noaccent")
        .unwrap();
    assert_eq!(rows(&mut db, probe), [["noaccent", "false", "true"]]);
    db.execute_one("RESET SESSION default_collation").unwrap();
    assert_eq!(rows(&mut db, probe), [["nocase.noaccent", "true", "true"]]);
    db.execute_one("SET SESSION default_collation=''").unwrap();
    assert_eq!(rows(&mut db, probe), [["", "false", "false"]]);
    db.execute("SET SESSION default_collation=DEFAULT; RESET default_collation")
        .unwrap();
    assert_eq!(rows(&mut other, probe), [["", "false", "false"]]);
    other
        .execute_one("PRAGMA default_collation='NoCase'")
        .unwrap();
    assert_eq!(rows(&mut db, probe), [["NoCase", "true", "false"]]);
    assert_eq!(
        rows(&mut Session::default(), probe),
        [["", "false", "false"]]
    );
}

#[test]
fn invalid_default_does_not_replace_prior_rules() {
    let mut db = Session::default();
    db.execute_one("SET default_collation='nocase'").unwrap();
    for name in ["'unknown'", "'nocase.bad'", "'C.nocase'", "NULL"] {
        let error = db
            .execute_one(&format!("SET default_collation={name}"))
            .unwrap_err();
        assert!(
            error.starts_with("Catalog Error: Collation") && error.contains("does not exist"),
            "{error}"
        );
        assert_eq!(rows(&mut db, "SELECT 'A'='a'"), [["true"]]);
    }
}

#[test]
fn default_is_a_fallback_not_a_column_type() {
    let mut db = Session::default();
    db.execute(
        "SET default_collation='NOCASE.NOACCENT';
        CREATE TABLE t(s VARCHAR, b VARCHAR COLLATE C, a VARCHAR COLLATE noaccent);
        INSERT INTO t VALUES ('É','É','É')",
    )
    .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT s, s='e', b='e', a='e', a='E', s='e' COLLATE nocase,
        s COLLATE POSIX='e', s LIKE 'e%', s LIKE 'e%' COLLATE C FROM t"
        ),
        [[
            "É", "true", "false", "false", "true", "false", "false", "true", "false"
        ]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT s BETWEEN 'e' AND 'e', s IN ('e'), s IN (SELECT 'e'),
        s IN ['e'], NULLIF(s,'e'), CASE s WHEN 'e' THEN 1 ELSE 0 END FROM t"
        ),
        [["true", "true", "true", "true", "NULL", "1"]]
    );
    db.execute_one("RESET GLOBAL default_collation").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT s='e', a='E' FROM t"),
        [["false", "true"]]
    );
}

#[test]
fn defaults_bypass_binary_fast_paths_but_not_constraints() {
    let mut db = Session::default();
    db.execute(
        "CREATE TABLE t(s VARCHAR PRIMARY KEY); SET default_collation=nocase;
        INSERT INTO t VALUES ('Z'),('a'),('A')",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT min(s), max(s), count(DISTINCT s) FROM t"),
        [["a", "Z", "2"]]
    );
    assert_eq!(
        rows(&mut db, "SELECT DISTINCT s FROM t ORDER BY s"),
        [["a"], ["Z"]]
    );
    assert_eq!(
        rows(&mut db, "SELECT s FROM t GROUP BY s ORDER BY s"),
        [["a"], ["Z"]]
    );
    assert_eq!(
        rows(&mut db, "SELECT s FROM t ORDER BY s COLLATE C"),
        [["A"], ["Z"], ["a"]]
    );
    assert_eq!(
        rows(&mut db, "SELECT rank() OVER (ORDER BY s) FROM t ORDER BY 1"),
        [["1"], ["1"], ["3"]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT count(*) FROM t JOIN (VALUES ('A')) u(s) USING(s)"
        ),
        [["2"]]
    );
    let out = db
        .execute_one("SELECT x FROM (VALUES (1),(1),(2)) t(x) GROUP BY x ORDER BY x")
        .unwrap();
    assert_eq!(out.rows, [vec![Value::Int(1)], vec![Value::Int(2)]]);
    assert_eq!(
        rows(
            &mut db,
            "SELECT 2 < 10, true=false, NULL='a', 2 BETWEEN 1 AND 10"
        ),
        [["true", "false", "NULL", "true"]]
    );
}

#[test]
fn prepared_and_parallel_queries_read_the_statement_default() {
    let mut db = Session::default();
    db.execute("PREPARE eq AS SELECT ?='a'; SET SESSION default_collation='NOCASE'; SET threads=2")
        .unwrap();
    assert_eq!(rows(&mut db, "EXECUTE eq('A')"), [["true"]]);
    let out = db
        .execute_one("SELECT current_setting('default_collation') FROM range(32768)")
        .unwrap();
    assert_eq!(out.rows.len(), 32768);
    assert!(
        out.rows
            .iter()
            .all(|r| matches!(&r[0], Value::Text(name) if name == "NOCASE"))
    );
    db.execute_one("RESET SESSION default_collation").unwrap();
    assert_eq!(rows(&mut db, "EXECUTE eq('A')"), [["false"]]);
}

#[test]
fn nocase_uses_simple_lowercase_before_like_matching() {
    let mut db = Session::default();
    db.execute_one("SET default_collation='nocase'").unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT 'İ'='i', 'İ' LIKE '_', 'İ' LIKE '__', 'ab' LIKE 'ab' ESCAPE 'A'"
        ),
        [["true", "true", "false", "false"]]
    );
}

#[test]
fn returning_and_qualify_use_collated_slots() {
    let mut db = Session::default();
    db.execute_one("CREATE TABLE t(s VARCHAR COLLATE nocase)")
        .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "INSERT INTO t VALUES ('A'), ('a') RETURNING s, s='a'"
        ),
        [["A", "true"], ["a", "true"]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT s AS x FROM t QUALIFY rank() OVER (ORDER BY s)=1 AND x='A' ORDER BY x COLLATE C"
        ),
        [["A"], ["a"]]
    );
}

#[test]
fn comparison_keys_do_not_replace_results() {
    let mut db = Session::default();
    assert_eq!(
        rows(
            &mut db,
            "SELECT 'É' = 'é', 'É' COLLATE nocase = 'é', 'É' COLLATE nocase = 'e',
    'É' = 'E' COLLATE noaccent, 'É' COLLATE noaccent = 'e', 'É' COLLATE nocase.noaccent = 'e',
    'é' COLLATE noaccent.nocase = 'E', 'É' COLLATE nocase, NULL COLLATE nocase = 'a'"
        ),
        [[
            "false", "true", "false", "true", "false", "true", "true", "É", "NULL"
        ]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT 'B' < 'a', 'B' COLLATE nocase > 'a', 'B' <> 'b' COLLATE nocase, 'B' BETWEEN 'a' AND 'c' COLLATE nocase"
        ),
        [["true", "true", "false", "true"]]
    );
}

#[test]
fn metadata_survives_aliases_joins_and_writes() {
    let mut db = Session::default();
    db.execute(
        "CREATE TABLE t(s STRING COLLATE NOACCENT.NOCASE);
    INSERT INTO t VALUES ('Hëllö'), ('World'), (NULL);
    CREATE TABLE u AS SELECT s AS label FROM t;
    UPDATE u SET label='WÖRLD' WHERE label='world';
    DELETE FROM u WHERE 'hello'=label;",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT s, label FROM t JOIN u ON s=label"),
        [["World", "WÖRLD"]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT v FROM (SELECT 'Crème' COLLATE nocase.noaccent AS v) d WHERE v='creme'"
        ),
        [["Crème"]]
    );
    assert_eq!(
        rows(&mut db, "SELECT s FROM t WHERE s COLLATE C='hello'").len(),
        0
    );
}

#[test]
fn ordering_grouping_and_peer_comparisons_preserve_spelling() {
    let mut db = Session::default();
    db.execute(
        "CREATE TABLE t(s VARCHAR COLLATE NOCASE); INSERT INTO t VALUES ('Z'),('a'),('A'),(NULL)",
    )
    .unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM t ORDER BY s LIMIT 1"), [["a"]]);
    assert_eq!(
        rows(&mut db, "SELECT s FROM t ORDER BY 1 COLLATE posix"),
        [["A"], ["Z"], ["a"], ["NULL"]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT s FROM t ORDER BY concat(s, '') COLLATE nocase"
        ),
        [["NULL"], ["a"], ["A"], ["Z"]]
    );
    assert_eq!(
        rows(&mut db, "SELECT s, count(*) FROM t GROUP BY s ORDER BY s"),
        [["a", "2"], ["Z", "1"], ["NULL", "1"]]
    );
    assert_eq!(rows(&mut db, "SELECT min(s) FROM t"), [["a"]]);
    assert_eq!(
        rows(&mut db, "SELECT max(s), count(distinct s) FROM t"),
        [["Z", "2"]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT s, rank() OVER (ORDER BY s) FROM t ORDER BY s"
        ),
        [["a", "1"], ["A", "1"], ["Z", "3"], ["NULL", "4"]]
    );
}

#[test]
fn invalid_and_incompatible_collations_fail_even_without_rows() {
    let mut db = Session::default();
    db.execute_one("CREATE TABLE t(s VARCHAR COLLATE nocase)")
        .unwrap();
    for sql in [
        "SELECT 'x' COLLATE unknown",
        "CREATE TABLE bad(i INT COLLATE nocase)",
        "SELECT 42 COLLATE nocase",
        "SELECT s FROM t WHERE s='x' COLLATE noaccent",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn combined_text_keeps_the_rightmost_explicit_collation() {
    let mut db = Session::default();
    for source in [
        "SELECT 'A' COLLATE noaccent UNION ALL SELECT 'a' COLLATE nocase",
        "VALUES ('A' COLLATE noaccent), ('a' COLLATE nocase)",
    ] {
        assert_eq!(
            rows(
                &mut db,
                &format!("SELECT s='a', s COLLATE C='a' FROM ({source}) t(s)")
            ),
            [["true", "false"], ["true", "true"]]
        );
    }
}

#[test]
fn explicit_grouping_uses_its_own_key() {
    let mut db = Session::default();
    db.execute("CREATE TABLE t(s VARCHAR); INSERT INTO t VALUES ('A'),('a')")
        .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT s COLLATE nocase, count(*) FROM t GROUP BY s COLLATE nocase"
        ),
        [["A", "2"]]
    );
    for projection in [
        "*",
        "t.*",
        "s",
        "s COLLATE C",
        "concat(s, 1)",
        "s, count(*)",
    ] {
        let sql = format!("SELECT {projection} FROM t GROUP BY s COLLATE nocase");
        assert!(
            db.execute_one(&sql)
                .unwrap_err()
                .contains("ungrouped column"),
            "{sql}"
        );
    }
    assert_eq!(
        rows(
            &mut db,
            "SELECT concat(s COLLATE nocase, 1) FROM t GROUP BY s COLLATE nocase"
        ),
        [["A1"]]
    );
    assert_eq!(
        rows(&mut db, "SELECT * FROM t GROUP BY s ORDER BY s"),
        [["A"], ["a"]]
    );
}

#[test]
fn invalid_setting_expression_cannot_mutate_threads() {
    let mut db = Session::default();
    db.execute_one("SET threads=1").unwrap();
    assert!(db.execute_one("SET threads=4 COLLATE nocase").is_err());
    assert_eq!(rows(&mut db, "SELECT current_setting('threads')"), [["1"]]);
}

#[test]
fn collated_keys_work_with_conditionals_using_and_arg_extremes() {
    let mut db = Session::default();
    db.execute("CREATE TABLE t(s VARCHAR COLLATE nocase); INSERT INTO t VALUES ('Z'),('a'),('A')")
        .unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT s, CASE s WHEN 'a' THEN 1 ELSE 0 END, NULLIF(s,'a') FROM t ORDER BY s COLLATE C"
        ),
        [["A", "1", "NULL"], ["Z", "0", "Z"], ["a", "1", "NULL"]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT arg_min(s,s),arg_max(s,s),count(distinct s) FROM t"
        ),
        [["a", "Z", "2"]]
    );
    assert_eq!(
        rows(&mut db, "SELECT count(*) FROM t a JOIN t b USING(s)"),
        [["5"]]
    );
}

#[test]
fn projected_page_honors_explicit_sort_collation() {
    let mut db = Session::default();
    db.execute("CREATE TABLE t(s VARCHAR, i INT); INSERT INTO t VALUES ('Z', 1), ('a', 2)")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT s FROM t ORDER BY s COLLATE nocase LIMIT 1"),
        [["a"]]
    );
    assert_eq!(
        rows(&mut db, "SELECT i FROM t ORDER BY s COLLATE nocase LIMIT 1"),
        [["2"]]
    );
    assert!(
        db.execute_one("SELECT i FROM t ORDER BY i COLLATE nocase LIMIT 1")
            .is_err()
    );
}

#[test]
fn declared_collation_does_not_change_which_expression_is_grouped() {
    let mut db = Session::default();
    db.execute_one("CREATE TABLE t(s VARCHAR COLLATE nocase)")
        .unwrap();
    assert!(
        db.execute_one("SELECT * FROM t GROUP BY s COLLATE nocase")
            .is_err()
    );
    db.execute_one("INSERT INTO t VALUES ('A'), ('a')").unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM t GROUP BY s"), [["A"]]);
    assert_eq!(
        rows(&mut db, "SELECT s COLLATE C, count(*) FROM t GROUP BY s"),
        [["A", "2"]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT s COLLATE C FROM t GROUP BY s COLLATE C ORDER BY 1"
        ),
        [["A"], ["a"]]
    );
}

#[test]
fn grouping_checks_both_sides_of_membership_and_subquery_scopes() {
    let mut db = Session::default();
    db.execute("CREATE TABLE t(s VARCHAR); INSERT INTO t VALUES ('A'), ('a')")
        .unwrap();
    for projection in [
        "s IN ('a')",
        "'a' IN (s)",
        "'a' IN [s]",
        "s IN (SELECT 'a')",
        "s COLLATE NOCASE IN ('a')",
    ] {
        let sql = format!("SELECT {projection} FROM t GROUP BY s COLLATE nocase");
        assert!(
            db.execute_one(&sql)
                .unwrap_err()
                .contains("ungrouped column"),
            "{sql}"
        );
    }
    assert_eq!(
        rows(
            &mut db,
            "SELECT s COLLATE nocase IN ('a'), 'a' IN (s COLLATE nocase), 'a' IN [s COLLATE nocase], s COLLATE nocase IN (SELECT 'a'), 'a' IN (SELECT s FROM t) FROM t GROUP BY s COLLATE nocase"
        ),
        [["true", "true", "true", "true", "true"]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT 'a' IN (SELECT s COLLATE nocase FROM t GROUP BY s COLLATE nocase)"
        ),
        [["true"]]
    );
    assert!(
        db.execute_one("SELECT 'a' IN (SELECT s FROM t GROUP BY s COLLATE nocase)")
            .is_err()
    );
}

#[test]
fn collated_constant_case_skips_unreachable_scalar_results() {
    let mut db = Session::default();
    for condition in [
        "'A' COLLATE nocase WHEN 'a'",
        "'é' WHEN 'e' COLLATE noaccent",
        "WHEN 'É' COLLATE nocase.noaccent = 'e'",
    ] {
        let sql = format!("SELECT CASE {condition} THEN 42 ELSE (SELECT i FROM range(2) t(i)) END");
        assert_eq!(rows(&mut db, &sql), [["42"]]);
    }
    assert!(
        db.execute_one(
            "SELECT CASE 'A' COLLATE nocase WHEN 'b' THEN 42 ELSE (SELECT i FROM range(2) t(i)) END"
        )
        .is_err()
    );
}

#[test]
fn conditional_replay_keeps_the_seeded_connection() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "SET threads=1; SET default_collation='nocase'; SELECT setseed(0.42);
         SELECT CASE 'A' WHEN 'a' THEN random() ELSE (SELECT i FROM range(2) t(i)) END",
        )
        .unwrap();
    assert_eq!(batch[3].rows, [vec![Value::Real(0.747204143391125)]]);
}

#[test]
fn constant_filters_bind_before_discarding_subquery_results() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "SET default_collation=nocase;
         SELECT (SELECT 42) WHERE 'A'='a';
         SELECT (SELECT i FROM range(2) t(i)) WHERE 'A'<>'a';
         SELECT 1 IN (SELECT 1 WHERE 'A'='a'),
                1 IN (SELECT 1 WHERE 'A' COLLATE C='a'),
                1 IN (SELECT 1 WHERE ('A'='a')=true),
                1 IN (SELECT 1 WHERE NULLIF('A','a') IS NULL);
         RESET default_collation;
         SELECT (SELECT 42) WHERE 'A'='a'",
        )
        .unwrap();
    assert_eq!(batch[1].rows, [[Value::Int(42)]]);
    assert!(batch[2].rows.is_empty());
    assert_eq!(batch[3].rows, [[true, false, true, true].map(Value::Bool)]);
    assert!(batch[5].rows.is_empty());
}

#[test]
fn subquery_filters_and_division_use_the_same_statement_settings() {
    let mut db = Session::default();
    let batch = db
        .execute(
            "SET integer_division=true;
             SET default_collation=nocase;
             SELECT (SELECT 5/2) WHERE 'A'='a';
             RESET integer_division;
             SELECT (SELECT 5/2) WHERE 'A'='a';
             RESET default_collation;
             SELECT (SELECT 5/2) WHERE 'A'='a'",
        )
        .unwrap();
    assert_eq!(batch[2].rows, [[Value::Int(2)]]);
    assert_eq!(batch[4].rows, [[Value::Real(2.5)]]);
    assert!(batch[6].rows.is_empty());
}

#[test]
fn collated_sort_resolves_qualified_star_before_input_names() {
    let mut db = Session::default();
    db.execute(
        "CREATE TABLE t(label VARCHAR); INSERT INTO t VALUES ('Z'), ('a');
                CREATE TABLE u(label VARCHAR); INSERT INTO u VALUES ('u')",
    )
    .unwrap();
    for sql in [
        "SELECT t.* FROM t, u ORDER BY label COLLATE nocase",
        "SELECT t.* FROM t QUALIFY rank() OVER (ORDER BY label)>0 ORDER BY label COLLATE nocase",
    ] {
        assert_eq!(rows(&mut db, sql), [["a"], ["Z"]]);
    }
}

#[test]
fn repeated_using_keys_sort_by_the_merged_value() {
    let mut db = Session::default();
    db.execute(
        "CREATE TABLE t(label VARCHAR); INSERT INTO t VALUES ('Z'), ('a');
                CREATE TABLE u(label VARCHAR); INSERT INTO u VALUES ('b')",
    )
    .unwrap();
    for projection in ["t.*, u.*", "t.label, u.label"] {
        let sql = format!(
            "SELECT {projection} FROM t FULL JOIN u USING(label) ORDER BY label COLLATE nocase"
        );
        assert_eq!(
            rows(&mut db, &sql),
            [["a", "NULL"], ["NULL", "b"], ["Z", "NULL"]]
        );
    }
    assert!(
        db.execute_one("SELECT t.*, u.* FROM t, u ORDER BY label COLLATE nocase")
            .is_err()
    );
}

#[test]
fn collated_sort_prefers_last_explicit_alias_over_using_key() {
    let mut db = Session::default();
    db.execute("CREATE TABLE t(k VARCHAR, x VARCHAR); INSERT INTO t VALUES ('a','2'),('b','3'),('c','1');
                CREATE TABLE u(k VARCHAR, y VARCHAR); INSERT INTO u VALUES ('a','3'),('b','1'),('c','2')").unwrap();
    assert_eq!(
        rows(
            &mut db,
            "SELECT x AS k, y AS k FROM t JOIN u USING(k) ORDER BY k COLLATE nocase"
        ),
        [["3", "1"], ["1", "2"], ["2", "3"]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT x AS k, u.k FROM t JOIN u USING(k) ORDER BY k COLLATE nocase"
        ),
        [["1", "c"], ["2", "a"], ["3", "b"]]
    );
}

use pointer::{
    Session,
    Value::{BigInt, Null},
};

fn scalar(s: &mut Session, sql: &str, n: i64) {
    assert_eq!(s.execute_one(sql).unwrap().rows, [vec![BigInt(n)]], "{sql}");
}

#[test]
fn order_by_reuses_identical_nextval_projection() {
    for name in ["'s'", "concat('s','')"] {
        let mut s = Session::default();
        s.execute("create sequence s").unwrap();
        let query =
            format!("select nextval({name}) as n from range(3) order by nextval({name}) desc");
        assert_eq!(
            s.execute_one(&query).unwrap().rows,
            [vec![BigInt(3)], vec![BigInt(2)], vec![BigInt(1)]]
        );
        scalar(&mut s, "select currval('s')", 3);
        scalar(&mut s, "select nextval('s')", 4);
    }
}

#[test]
fn nextval_sort_after_wildcard_distinguishes_arguments() {
    for (key, current, next_t) in [("'s'", 3, 1), ("'t'", 3, 4), ("'main.s'", 6, 1)] {
        let mut s = Session::default();
        s.execute("create sequence s; create sequence t").unwrap();
        let query =
            format!("select *, nextval('s') from range(3) t(i) order by nextval({key}) desc");
        let rows = s.execute_one(&query).unwrap().rows;
        assert_eq!(
            rows,
            [
                vec![BigInt(2), BigInt(3)],
                vec![BigInt(1), BigInt(2)],
                vec![BigInt(0), BigInt(1)],
            ]
        );
        scalar(&mut s, "select currval('s')", current);
        scalar(&mut s, "select nextval('t')", next_t);
    }
}

#[test]
fn identity_and_options() {
    let mut s = Session::default();
    s.execute("CREATE TABLE s(i int); CREATE SEQUENCE main.S START WITH 100 INCREMENT BY 2 NO MINVALUE NO MAXVALUE NO CYCLE; CREATE SEQUENCE IF NOT EXISTS s START 10").unwrap();
    assert!(s.execute_one("CREATE SEQUENCE s").is_err());
    assert!(s.execute_one("SELECT currval('S')").is_err());
    assert_eq!(
        s.execute_one("SELECT nextval('main.s'),nextval('\"S\"'),currval('s'),nextval(NULL)")
            .unwrap()
            .rows,
        [vec![BigInt(100), BigInt(102), BigInt(102), Null]]
    );
    s.execute("CREATE OR REPLACE SEQUENCE s INCREMENT -3")
        .unwrap();
    assert!(s.execute_one("SELECT currval('s')").is_err());
    scalar(&mut s, "SELECT nextval('s')", -1);
    scalar(&mut s, "SELECT nextval('s')", -4);
    s.execute("DROP SEQUENCE s; DROP SEQUENCE IF EXISTS s; SELECT * FROM s")
        .unwrap();
    assert!(s.execute_one("SELECT nextval('s') FROM range(0)").is_err());
    assert!(s.execute_one("DROP SEQUENCE s").is_err());
    for options in [
        "increment 0",
        "minvalue 5 maxvalue 5",
        "cycle start 0",
        "start null",
        "increment 1.2",
        "start 9223372036854775808",
        "minvalue 1 no minvalue",
        "cycle no cycle",
        "start 1 start 2",
        "increment 2 increment by 3",
        "cache 10",
    ] {
        assert!(
            s.execute_one(&format!("CREATE SEQUENCE bad {options}"))
                .is_err(),
            "{options}"
        );
    }
}

#[test]
fn checked_bounds_cycle_and_setval() {
    let mut s = Session::default();
    s.execute("CREATE SEQUENCE upseq START 9223372036854775807; CREATE SEQUENCE downseq INCREMENT -1 START -9223372036854775808 CYCLE; CREATE SEQUENCE exhausted MAXVALUE 4 START 5").unwrap();
    scalar(&mut s, "SELECT nextval('upseq')", i64::MAX);
    for _ in 0..2 {
        assert!(
            s.execute_one("SELECT nextval('upseq')")
                .unwrap_err()
                .contains("maximum")
        );
        assert!(s.execute_one("SELECT nextval('exhausted')").is_err());
    }
    scalar(&mut s, "SELECT currval('upseq')", i64::MAX);
    scalar(&mut s, "SELECT nextval('downseq')", i64::MIN);
    scalar(&mut s, "SELECT nextval('downseq')", -1);
    s.execute("CREATE SEQUENCE c MAXVALUE 5 INCREMENT -4 MINVALUE -2 CYCLE")
        .unwrap();
    assert_eq!(
        s.execute_one("SELECT nextval('c') FROM range(3)")
            .unwrap()
            .rows,
        [vec![BigInt(5)], vec![BigInt(1)], vec![BigInt(5)]]
    );
    scalar(&mut s, "SELECT setval('c',0,false)", 0);
    scalar(&mut s, "SELECT currval('c')", 5);
    scalar(&mut s, "SELECT nextval('c')", 0);
    scalar(&mut s, "SELECT setval('c',4)", 4);
    assert!(s.execute_one("SELECT setval('c',6)").is_err());
    scalar(&mut s, "SELECT nextval('c')", 0);
    s.execute("CREATE SEQUENCE entire MINVALUE -9223372036854775808 START 9223372036854775807")
        .unwrap();
    assert!(s.execute_one("SELECT nextval('entire')").is_err());
}

#[test]
fn ordered_volatile_projection_and_defaults() {
    let mut s = Session::default();
    s.execute(
        "SET threads=4; CREATE SEQUENCE s; CREATE TABLE t(id BIGINT DEFAULT nextval('s'), n INT)",
    )
    .unwrap();
    assert!(s.execute_one("SELECT currval('s')").is_err());
    s.execute("INSERT INTO t(n) VALUES (9),(10); INSERT INTO t VALUES (99,11)")
        .unwrap();
    assert_eq!(
        s.execute_one("SELECT id FROM t ORDER BY id").unwrap().rows,
        [vec![BigInt(1)], vec![BigInt(2)], vec![BigInt(99)]]
    );
    assert!(s.execute_one("DROP SEQUENCE s").is_err());
    let rows = s
        .execute_one("SELECT abs(nextval('s')) + 1 FROM range(50000) t(i) WHERE i >= 10")
        .unwrap()
        .rows;
    assert_eq!(rows.len(), 49990);
    for (i, r) in rows.iter().enumerate() {
        assert_eq!(r, &[BigInt(i as i64 + 4)]);
    }
    s.execute("DROP TABLE t; DROP SEQUENCE s").unwrap();
}

#[test]
fn consumption_survives_rollback_but_ddl_does_not() {
    let mut s = Session::default();
    let mut other = s.connect();
    s.execute("BEGIN; CREATE SEQUENCE s").unwrap();
    assert!(other.execute_one("SELECT nextval('s')").is_err());
    s.execute("COMMIT; BEGIN; SELECT nextval('s')").unwrap();
    scalar(&mut other, "SELECT currval('s')", 1);
    scalar(&mut other, "SELECT nextval('s')", 2);
    s.execute(
        "SELECT setval('s',55); DROP SEQUENCE s; CREATE SEQUENCE s; SELECT nextval('s'); ROLLBACK",
    )
    .unwrap();
    scalar(&mut other, "SELECT nextval('s')", 56);
    s.execute("BEGIN; CREATE TABLE pending(i INT); DROP SEQUENCE s")
        .unwrap();
    other
        .execute("CREATE OR REPLACE SEQUENCE s START 88")
        .unwrap();
    assert!(s.execute_one("COMMIT").is_err());
    assert!(other.execute_one("SELECT * FROM pending").is_err());
    scalar(&mut s, "SELECT nextval('s')", 88);
    s.execute("BEGIN; CREATE TABLE dep(i BIGINT DEFAULT nextval('s'))")
        .unwrap();
    other.execute("DROP SEQUENCE s").unwrap();
    assert!(s.execute_one("COMMIT").is_err());
}

#[test]
fn explicit_defaults_and_failed_writes() {
    let mut s = Session::default();
    s.execute(
        "CREATE SEQUENCE s; CREATE TABLE t(id BIGINT DEFAULT nextval('s'), n INT);
        SELECT nextval('s') FROM range(10) LIMIT 0;
        INSERT INTO t VALUES (DEFAULT,3),(DEFAULT,4)",
    )
    .unwrap();
    scalar(&mut s, "SELECT currval('s')", 2);
    assert!(
        s.execute_one("INSERT INTO t VALUES (nextval('s'),'bad')")
            .is_err()
    );
    scalar(&mut s, "SELECT currval('s')", 3);
    assert_eq!(
        s.execute_one("SELECT id FROM t ORDER BY id").unwrap().rows,
        [vec![BigInt(1)], vec![BigInt(2)]]
    );
    s.execute("ALTER TABLE t ALTER COLUMN id DROP DEFAULT; DROP SEQUENCE s")
        .unwrap();
}

#[test]
fn concurrent_consumers_share_one_counter() {
    let mut s = Session::default();
    s.execute("CREATE SEQUENCE s").unwrap();
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let mut c = s.connect();
            std::thread::spawn(move || {
                c.execute("BEGIN").unwrap();
                let rows = c
                    .execute_one("SELECT nextval('s') FROM range(500)")
                    .unwrap()
                    .rows;
                c.execute("ROLLBACK").unwrap();
                rows
            })
        })
        .collect();
    let mut values: Vec<_> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .map(|row| match row[0] {
            BigInt(n) => n,
            _ => panic!("expected BIGINT"),
        })
        .collect();
    values.sort_unstable();
    assert_eq!(values, (1..=2000).collect::<Vec<_>>());
    scalar(&mut s, "SELECT currval('s')", 2000);
}

#[test]
fn bigint_text_bounds() {
    let mut s = Session::default();
    s.execute("create table ids(id bigint)").unwrap();
    assert!(
        s.execute_one("insert into ids values ('-9223372036854775809')")
            .is_err()
    );
    s.execute("insert into ids values ('-9223372036854775808')")
        .unwrap();
    scalar(&mut s, "select id from ids", i64::MIN);
}

#[test]
fn group_keys_use_common_numeric_type() {
    let mut s = Session::default();
    let grouped = |values: &str| format!("select x from (values {values}) t(x) group by x");
    assert_eq!(
        s.execute_one(&grouped("(9007199254740994),(9007199254740994.0)"))
            .unwrap()
            .rows
            .len(),
        1
    );
    assert_eq!(
        s.execute_one(&grouped("(9007199254740992),(9007199254740993)"))
            .unwrap()
            .rows
            .len(),
        2
    );
}

#[test]
fn repeated_nextval_sort_resolves_after_wildcard_expansion() {
    for (projection, suffix) in [
        ("*, nextval('s'), row_number() over() r", ""),
        ("t.*, nextval('s'), row_number() over() r", "qualify r > 0"),
        ("*, nextval('s')", "group by i"),
    ] {
        let mut s = Session::default();
        s.execute("create sequence s").unwrap();
        let query =
            format!("select {projection} from range(3) t(i) {suffix} order by nextval('s') desc");
        let rows = s.execute_one(&query).unwrap().rows;
        assert_eq!(rows.len(), 3);
        for (row, i) in rows.iter().zip((0..3).rev()) {
            assert_eq!(row[..2], [BigInt(i), BigInt(i + 1)]);
        }
        scalar(&mut s, "select currval('s')", 3);
    }
}

#[test]
fn window_sort_binding_preserves_seeded_stream_order() {
    let mut s = Session::default();
    s.execute("create sequence s; select setseed(0.42)")
        .unwrap();
    let output = s
        .execute_one(
            "select nextval('s'), x, row_number() over(order by random()) r
        from (select random() x) t order by nextval('s')",
        )
        .unwrap();
    assert_eq!(output.rows[0][1], pointer::Value::Real(0.747204143391125));
}

#[test]
fn invalid_window_order_binds_before_sequence_projection() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    for (projection, invalid) in [
        ("nextval('s'), row_number() over() r", "3"),
        ("*, nextval('s'), row_number() over() r", "4"),
        ("nextval('s'), *, row_number() over() r", "missing"),
    ] {
        let query =
            format!("select {projection} from range(3) t(i) order by nextval('s'), {invalid}");
        assert!(s.execute_one(&query).unwrap_err().contains("ORDER BY"));
    }
    scalar(&mut s, "select nextval('s')", 1);
}

#[test]
fn prepared_calls_rebind_after_replacement() {
    let mut s = Session::default();
    s.execute(
        "create sequence seq; prepare q as select currval(concat('se','q')); select nextval('seq')",
    )
    .unwrap();
    scalar(&mut s, "execute q", 1);
    s.execute("drop sequence seq").unwrap();
    assert!(s.execute_one("execute q").is_err());
    s.execute("create sequence seq start 10; select nextval('seq')")
        .unwrap();
    scalar(&mut s, "execute q", 10);
}

#[test]
fn nested_defaults_remain_deferred_across_alter_and_conflict() {
    let mut s = Session::default();
    s.execute(
        "create sequence s; create table t(k int primary key); insert into t values (1),(2);
        alter table t add column id bigint default case when true then nextval('s') else 0 end",
    )
    .unwrap();
    scalar(&mut s, "select currval('s')", 2);
    assert!(s.execute_one("drop sequence s").is_err());
    scalar(
        &mut s,
        "insert into t(id,k) values (99,1) on conflict(k) do update set id=default returning id",
        3,
    );
    scalar(
        &mut s,
        "insert into t(id,k) values (default,3) returning id",
        4,
    );
    s.execute("alter table t drop column id; drop sequence s")
        .unwrap();
}

#[test]
fn exhausted_backfill_preserves_original_rows() {
    let mut s = Session::default();
    s.execute("create sequence s maxvalue 2 start 2; create table t(k bigint); insert into t values (1),(2)").unwrap();
    assert!(
        s.execute_one("alter table t add column id bigint default nextval('s')")
            .is_err()
    );
    scalar(&mut s, "select currval('s')", 2);
    assert_eq!(
        s.execute_one("select * from t order by k").unwrap().rows,
        [vec![BigInt(1)], vec![BigInt(2)]]
    );
    s.execute("drop sequence s").unwrap();
}

#[test]
fn temporary_tables_survive_rejected_sequence_ddl() {
    let mut s = Session::default().load_temporary().unwrap();
    s.execute("create table t(i bigint); insert into t values (42)")
        .unwrap();
    assert!(s.execute_one("create sequence s").is_err());
    scalar(&mut s.restart().unwrap(), "select i from t", 42);
}

#[test]
fn qualify_rejects_volatile_aliases_without_advancing() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    assert!(
        s.execute_one(
            "select nextval('s') as n, row_number() over() as r from range(4) qualify n<3"
        )
        .unwrap_err()
        .contains("side effects")
    );
    scalar(&mut s, "select nextval('s')", 1);
}

#[test]
fn quoted_default_can_be_reused() {
    let mut s = Session::default();
    s.execute(r#"create sequence "a.b"; create table t(id bigint default nextval('"a.b"'))"#)
        .unwrap();
    let description = s.execute_one("describe t").unwrap();
    let pointer::Value::Text(sql) = &description.rows[0][4] else {
        panic!("missing default")
    };
    scalar(&mut s, &format!("select {sql}"), 1);
}

#[test]
fn variable_names_must_not_consume_sequences() {
    let mut s = Session::default();
    s.execute("create sequence s; set variable v1='ok'")
        .unwrap();
    assert!(
        s.execute_one("select getvariable(concat('v',nextval('s')))")
            .unwrap_err()
            .contains("constant")
    );
    scalar(&mut s, "select nextval('s')", 1);
}

#[test]
fn qualify_binds_before_sequence_bearing_derived_sources() {
    let mut s = Session::default();
    s.execute("CREATE SEQUENCE s").unwrap();
    let query = "SELECT nextval('s') AS n, row_number() OVER () AS r
                 FROM (SELECT nextval('s') AS x) t QUALIFY";
    let error = s.execute_one(&format!("{query} n < 3")).unwrap_err();
    assert!(error.contains("side effects"));
    assert!(
        s.execute_one("SELECT currval('s')")
            .unwrap_err()
            .contains("not yet defined")
    );
    scalar(&mut s, "SELECT nextval('s')", 1);

    let output = s.execute_one(&format!("{query} r = 1")).unwrap();
    assert_eq!(output.rows[0][0], BigInt(2));
    scalar(&mut s, "SELECT currval('s')", 2);
}

#[test]
fn first_rank_skips_sequence_keys_and_scalar_binding_preserves_live_values() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let output = s
        .execute_one(
            "select nextval('s') n, row_number() over(order by x) r
             from (select nextval('s') x) t qualify r=1",
        )
        .unwrap();
    assert_eq!(output.rows, [vec![BigInt(1), pointer::Value::Int(1)]]);
    scalar(&mut s, "select currval('s')", 1);
    scalar(&mut s, "select (select nextval('s')) limit (select 1)", 2);
    scalar(&mut s, "select currval('s')", 2);
}

#[test]
fn qualify_keeps_live_derived_sequence_inputs() {
    use pointer::Value::Int;
    for (projection, window, predicate, expected) in [
        (
            "t.x,",
            "",
            "qualify r = 1",
            vec![BigInt(1), BigInt(2), Int(1)],
        ),
        ("", "", "where x = 1 qualify r = 1", vec![BigInt(2), Int(1)]),
        ("", "", "qualify x = 1", vec![BigInt(2), Int(1)]),
        (
            "",
            "partition by x",
            "qualify r = 1",
            vec![BigInt(2), Int(1)],
        ),
    ] {
        let mut s = Session::default();
        s.execute("create sequence s").unwrap();
        let query = format!(
            "select {projection} nextval('s') n, row_number() over ({window}) r
            from (select nextval('s') unused, nextval('s') x) t {predicate}"
        );
        assert_eq!(s.execute_one(&query).unwrap().rows, [expected]);
        scalar(&mut s, "select currval('s')", 2);
    }
}

#[test]
fn qualify_schema_check_does_not_consume_in_subquery() {
    let mut s = Session::default();
    s.execute("CREATE SEQUENCE s").unwrap();
    let query = "SELECT nextval('s') AS n, row_number() OVER () AS r
                 FROM (SELECT 1 AS i WHERE 1 IN (SELECT nextval('s'))) t QUALIFY";
    assert!(
        s.execute_one(&format!("{query} n < 3"))
            .unwrap_err()
            .contains("side effects")
    );
    let output = s.execute_one(&format!("{query} r = 1")).unwrap();
    assert_eq!(output.rows[0][0], BigInt(2));
    scalar(&mut s, "SELECT currval('s')", 2);
}

#[test]
fn foldable_zero_limit_binds_in_subqueries_without_advancing() {
    let mut s = Session::default();
    s.execute("CREATE SEQUENCE s").unwrap();
    for limit in ["0", "1-1", "0 offset nextval('s')"] {
        let sql = format!("select 1 in (select nextval('s')) limit {limit}");
        assert!(s.execute_one(&sql).unwrap().rows.is_empty());
    }
    for sql in [
        "select 1 in (select missing) limit 0",
        "select 1 in (select nextval('s'), 2) limit 0",
        "select nextval('s') limit 0 offset missing",
        "select nextval('s') limit 0 offset -1",
        "select nextval('s') limit if(1 in (select missing), 0, 1)",
    ] {
        assert!(s.execute_one(sql).is_err(), "{sql}");
    }
    scalar(&mut s, "select nextval('s')", 1);
}

#[test]
fn bind_before_resetting_sequence_in_row_count() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    scalar(&mut s, "select nextval('s')", 1);
    for clause in ["limit", "offset"] {
        let sql = format!("select 1 in (select missing) {clause} setval('s', 10)");
        assert!(s.execute_one(&sql).unwrap_err().contains("missing"));
        scalar(&mut s, "select currval('s')", 1);
    }
    scalar(&mut s, "select nextval('s')", 2);
}

#[test]
fn runtime_zero_limit_executes_its_input() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let limit = "if(1 in (select 1), 0, 1)";
    let sql = format!("select 1 in (select nextval('s')) limit {limit}");
    assert!(s.execute_one(&sql).unwrap().rows.is_empty());
    scalar(&mut s, "select nextval('s')", 2);
    let sql = format!("select nextval('s') limit {limit}");
    assert!(s.execute_one(&sql).unwrap().rows.is_empty());
    scalar(&mut s, "select currval('s')", 3);
    scalar(
        &mut s,
        "select nextval('s') limit if(nextval('s')=4,0,1)",
        4,
    );
    scalar(&mut s, "select currval('s')", 5);
}

#[test]
fn runtime_limit_stops_at_vector_boundaries() {
    for (limit, consumed) in [(0, 2048), (1, 2048), (2048, 2048), (2049, 4096)] {
        let mut s = Session::default();
        s.execute(&format!("create sequence s maxvalue {}", consumed + 1))
            .unwrap();
        let sql =
            format!("select nextval('s') from range(6000) limit if(1 in (select 1), {limit}, 9)");
        assert_eq!(s.execute_one(&sql).unwrap().rows.len(), limit);
        scalar(&mut s, "select nextval('s')", consumed + 1);
    }
}

#[test]
fn discarded_qualify_outputs_keep_membership_inputs_not_sibling_updates() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let sql = "select x, row_number() over () r from
        (select nextval('s') unused, currval('s') x) t qualify r=1";
    assert!(s.execute_one(sql).unwrap_err().contains("not yet defined"));
    scalar(&mut s, "select nextval('s')", 1);
    assert_eq!(s.execute_one(sql).unwrap().rows[0][0], BigInt(1));
    scalar(&mut s, "select currval('s')", 1);
    for (expr, expected) in [
        ("if(1 in (select nextval('s')),nextval('s'),0)", 2),
        ("nextval('s') in (select nextval('s'))", 4),
    ] {
        s.execute_one(&format!(
            "select row_number() over () r from (select {expr} unused) t qualify r=1"
        ))
        .unwrap();
        scalar(&mut s, "select currval('s')", expected);
    }
}

#[test]
fn set_operation_rejects_row_count_subqueries_before_execution() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    for clause in ["limit", "limit 0 offset"] {
        let sql = format!(
            "select nextval('s') union all select 2 {clause} if(1 in (select nextval('s')),1,0)"
        );
        assert!(
            s.execute_one(&sql)
                .unwrap_err()
                .contains("Subquery in LIMIT/OFFSET")
        );
    }
    let nested = "select setval('s', 10) union all
        select * from (select 1 union all select 2 limit if(1 in (select 1), 1, 0)) t";
    assert!(
        s.execute_one(nested)
            .unwrap_err()
            .contains("Subquery in LIMIT/OFFSET")
    );
    scalar(&mut s, "select nextval('s')", 1);
}

#[test]
fn invalid_set_pagination_does_not_cancel_earlier_commit() {
    let invalid = "select 1 union all select 2 limit if(1 in (select 1),1,0)";
    for prefix in ["", "prepare p as "] {
        let mut s = Session::default();
        let mut peer = s.connect();
        s.execute("create table t(i int); begin; insert into t values (1)")
            .unwrap();
        assert!(
            s.execute(&format!("commit; {prefix}{invalid}"))
                .unwrap_err()
                .contains("Subquery in LIMIT/OFFSET")
        );
        scalar(&mut peer, "select count(*) from t", 1);
    }
}

#[test]
fn prepared_shared_calls_ignore_later_temporary_shadowing() {
    let mut s = Session::default();
    assert!(s.execute("prepare missing as select nextval('s')").is_err());
    s.execute(
        "create sequence s start 100;
         prepare p as select nextval('s');
         prepare c as select currval('main.s');
         prepare w as select setval('s',300);
         create temp sequence s",
    )
    .unwrap();
    scalar(&mut s, "execute p", 100);
    scalar(&mut s, "execute c", 100);
    scalar(&mut s, "execute w", 300);
    scalar(&mut s, "select nextval('s')", 1);
    scalar(&mut s, "execute p", 301);
    s.execute("begin; create sequence x").unwrap();
    scalar(&mut s, "execute p", 2);
    s.execute("rollback").unwrap();
    scalar(&mut s, "execute p", 302);
    let mut peer = s.connect();
    peer.execute("begin; create table unrelated(i int)")
        .unwrap();
    scalar(&mut s, "execute p", 303);
    peer.execute("commit").unwrap();
    scalar(&mut s, "execute p", 3);
}

#[test]
fn prepared_sequences_rebind_for_temporary_dependencies_and_untyped_arguments() {
    let mut s = Session::default();
    s.execute(
        "create sequence s start 100;
         prepare typed as select nextval('s') + ?::integer;
         prepare untyped as select nextval('s') + ?;
         create temp sequence s;
         prepare local_seq as select nextval('s')",
    )
    .unwrap();
    scalar(&mut s, "execute typed(1)", 101);
    scalar(&mut s, "execute untyped(1)", 2);
    scalar(&mut s, "execute typed(1::bigint)", 3);
    s.execute("drop sequence temp.s").unwrap();
    scalar(&mut s, "execute local_seq", 101);
    s.execute("create temp sequence s start 50").unwrap();
    scalar(&mut s, "execute local_seq", 50);
}

#[test]
fn temporary_shadowing_and_qualified_calls() {
    let mut s = Session::default();
    s.execute(
        "create sequence s start 100;
        prepare q as select nextval('s');
        create temporary sequence main.S minvalue 3 maxvalue 5 start with 4 cycle;
        create temp sequence if not exists s start 40",
    )
    .unwrap();
    assert!(s.execute_one("create temp sequence s").is_err());
    assert!(s.execute_one("create sequence temp.x").is_err());
    assert!(s.execute_one("create temp sequence memory.x").is_err());
    scalar(&mut s, "execute q", 100);
    assert_eq!(
        s.execute_one("select nextval('main.s'),nextval('temp.main.s'),nextval('memory.s')")
            .unwrap()
            .rows,
        [vec![BigInt(4), BigInt(5), BigInt(101)]]
    );
    s.execute("create or replace sequence s start 200").unwrap();
    scalar(&mut s, "select currval('temp.s')", 5);
    scalar(&mut s, "select nextval('memory.main.s')", 200);
    s.execute("drop sequence main.s; drop sequence if exists temp.s")
        .unwrap();
    assert!(s.execute_one("select nextval('temp.s')").is_err());
    scalar(&mut s, "execute q", 201);
}

#[test]
fn temporary_ddl_rolls_back_but_existing_counters_do_not() {
    let mut s = Session::default();
    s.execute("begin; create local temporary sequence temp.s; commit; begin")
        .unwrap();
    scalar(&mut s, "select nextval('s')", 1);
    scalar(&mut s, "select setval('s', 10, false)", 10);
    s.execute("create or replace temp sequence s start 30")
        .unwrap();
    scalar(&mut s, "select nextval('s')", 30);
    s.execute("drop sequence s; create temp sequence x; rollback")
        .unwrap();
    assert!(s.execute_one("select currval('x')").is_err());
    assert!(s.execute_one("select nextval('x')").is_err());
    scalar(&mut s, "select currval('s')", 1);
    scalar(&mut s, "select nextval('s')", 10);
    let mut other = s.connect();
    s.execute("begin; drop sequence s; create sequence shared")
        .unwrap();
    other.execute("create sequence shared").unwrap();
    assert!(s.execute_one("commit").is_err());
    scalar(&mut s, "select nextval('s')", 11);
}

#[test]
fn concurrent_connections_never_publish_temporary_counters() {
    let mut db = Session::default();
    db.execute("create sequence s start 100; create temp sequence private_seq")
        .unwrap();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for start in [10, 20] {
            let mut conn = db.connect();
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                assert!(conn.execute_one("select nextval('private_seq')").is_err());
                conn.execute(&format!("begin; create temp sequence s start {start}"))
                    .unwrap();
                conn.execute("commit").unwrap();
                scalar(&mut conn, "select nextval('s')", start);
                scalar(&mut conn, "select setval('s', 42)", 42);
                scalar(&mut conn, "select nextval('s')", 43);
            });
        }
    });
    let mut survivor = db.connect();
    drop(db);
    assert!(
        survivor
            .execute_one("select nextval('private_seq')")
            .is_err()
    );
    scalar(&mut survivor, "select nextval('s')", 100);
}

#[test]
fn defaults_follow_the_inserting_connection_without_leaking_dependencies() {
    let mut a = Session::default();
    a.execute(
        "create sequence s start 100;
        create table t(k int primary key, i bigint default nextval('s'));
        create temp sequence s start 10;
        create table u(k int, i bigint default case when true then nextval('s') else 0 end)",
    )
    .unwrap();
    let mut b = a.connect();
    scalar(&mut a, "insert into t(k) values (1) returning i", 10);
    scalar(&mut b, "insert into u values (1,default) returning i", 100);
    scalar(
        &mut a,
        "insert into t values(1,0) on conflict(k) do update set i=default returning i",
        11,
    );
    a.execute("drop sequence s").unwrap();
    assert!(a.execute_one("drop sequence s").is_err());
    a.execute("drop table t; drop sequence s").unwrap();
    assert!(b.execute_one("insert into u(k) values(2)").is_err());
    b.execute("create temp sequence s start 30").unwrap();
    scalar(&mut b, "insert into u(k) values(3) returning i", 30);
    assert!(a.execute_one("insert into u(k) values(4)").is_err());
}

#[test]
fn temporary_sequences_survive_checkpoint_not_restart() {
    let mut s = Session::default().load_temporary().unwrap();
    s.execute("create temp sequence s; checkpoint").unwrap();
    scalar(&mut s, "select nextval('s')", 1);
    assert!(
        s.execute_one("create table t(i bigint default nextval('s'))")
            .is_err()
    );
    let mut s = s.restart().unwrap();
    assert!(s.execute_one("select nextval('s')").is_err());
}

#[test]
fn computed_insert_binds_temporary_defaults_without_advancing_them() {
    let mut s = Session::default();
    s.execute(
        "create temp sequence s start 10;
        create table src as select i from range(3) t(i);
        create table dst(i bigint default nextval('s'), v varchar)",
    )
    .unwrap();
    let insert = "insert into dst select i-1, concat('new',i-1) from src";
    assert!(
        s.connect()
            .execute_one(insert)
            .unwrap_err()
            .contains("Sequence s does not exist")
    );
    scalar(&mut s, insert, 3);
    scalar(&mut s, "select nextval('s')", 10);
    s.execute("select setseed(0.42)").unwrap();
    scalar(
        &mut s,
        "select setval('s', cast(random()*100 as bigint))",
        75,
    );
    scalar(&mut s, "select nextval('s')", 76);
}

#[test]
fn narrow_negation_does_not_consume_sequences_while_binding() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let result = s
        .execute_one("select -nextval('s')::tinyint, currval('s')")
        .unwrap();
    assert_eq!(result.rows, [vec![pointer::Value::TinyInt(-1), BigInt(1)]]);
    s.execute(
        "select -nextval('s')::smallint limit 0;
               create table t(i tinyint default -nextval('s')::tinyint)",
    )
    .unwrap();
    scalar(&mut s, "select currval('s')", 1);
    s.execute("insert into t values (default)").unwrap();
    let result = s.execute_one("select i, currval('s') from t").unwrap();
    assert_eq!(result.rows, [vec![pointer::Value::TinyInt(-2), BigInt(2)]]);
}

#[test]
fn runtime_page_bounds_filters_for_discarded_projections() {
    for sql in [
        "select exists(select 1 from range(6000) where nextval('s')>0 limit (select 1))",
        "select row_number() over(order by i) r from
         (select 1 i from range(6000) where nextval('s')>0 limit (select 1)) t qualify r=1",
    ] {
        let mut s = Session::default();
        s.execute("create sequence s maxvalue 2048").unwrap();
        assert_eq!(s.execute_one(sql).unwrap().rows.len(), 1);
        scalar(&mut s, "select currval('s')", 2048);
    }
}

#[test]
fn computed_insert_page_uses_runtime_sequence_offset() {
    let mut s = Session::default();
    // A full scan of the combined table would exceed the million-row limit.
    s.execute(
        "create sequence s start 500000;
         create table src as select i, concat('old',i) v from range(500001) t(i);
         create table dst as select * from src;
         insert into dst select i+1, concat('new',i+1) from src",
    )
    .unwrap();
    let page = s
        .execute_one("select * from dst limit 2 offset nextval('s')")
        .unwrap();
    assert_eq!(
        page.rows,
        [
            vec![BigInt(500000), pointer::Value::Text("old500000".into())],
            vec![BigInt(1), pointer::Value::Text("new1".into())]
        ]
    );
    scalar(&mut s, "select currval('s')", 500000);
}

#[test]
fn setval_initializes_nested_random_stream() {
    let mut s = Session::default();
    s.execute("create sequence s; select setseed(0.42)")
        .unwrap();
    scalar(
        &mut s,
        "select setval('s', cast(random()*100 as bigint))",
        75,
    );
    scalar(&mut s, "select nextval('s')", 76);
}

#[test]
fn volatile_variable_name_does_not_cancel_earlier_commit() {
    let mut s = Session::default();
    let mut peer = s.connect();
    s.execute("create sequence s; create table t(i int); begin; insert into t values (1)")
        .unwrap();
    assert!(
        s.execute("commit; select getvariable(concat('v',nextval('s')))")
            .unwrap_err()
            .contains("constant")
    );
    scalar(&mut peer, "select count(*) from t", 1);
    scalar(&mut peer, "select nextval('s')", 1);
}

#[test]
fn grouped_exists_binds_order_before_compact_offset() {
    let mut s = Session::default();
    s.execute(
        "create sequence s; create table src as select i from range(5) t(i);
         create table dst(i bigint, v varchar);
         insert into dst select i, concat('x',i) from src",
    )
    .unwrap();
    let query = "select exists((select * from dst limit 2 offset setval('s',10))";
    for branch in ["", " union all select 1, 'a'"] {
        assert!(
            s.execute_one(&format!("{query}{branch} order by missing)"))
                .unwrap_err()
                .contains("ORDER BY")
        );
    }
    scalar(&mut s, "select nextval('s')", 1);
    s.execute_one(&format!("{query} order by i)")).unwrap();
    scalar(&mut s, "select currval('s')", 10);
}

#[test]
fn grouped_offset_does_not_reserve_random_before_earlier_branch() {
    let mut s = Session::default();
    s.execute("create sequence s; select setseed(0.42)")
        .unwrap();
    let output = s
        .execute_one(
            "select (select random() union all
         (select 1.0 offset setval('s',cast(random()*100 as bigint))))",
        )
        .unwrap();
    assert_eq!(output.rows, [vec![pointer::Value::Real(0.747204143391125)]]);
    scalar(&mut s, "select currval('s')", 44);
}

#[test]
fn separate_nextvals_are_projected_by_column_and_sorted_once() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let output = s
        .execute_one("select nextval('s'), nextval('s') from range(3) order by nextval('s') desc")
        .unwrap();
    assert_eq!(
        output.rows,
        [
            vec![BigInt(3), BigInt(6)],
            vec![BigInt(2), BigInt(5)],
            vec![BigInt(1), BigInt(4)],
        ]
    );
    scalar(&mut s, "select currval('s')", 6);
    scalar(&mut s, "select nextval('s')", 7);
}

#[test]
fn near_cap_union_runs_where_and_qualify_on_each_vector() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let result = s
        .execute_one(
            "select i,i from range(997952) t(i) union all
         select nextval('s'),row_number() over() r from range(2049)
         where nextval('s')>0 qualify currval('s')>2048 offset 997952",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![BigInt(2050), BigInt(2049)]]);
    scalar(&mut s, "select currval('s')", 2050);
}

#[test]
fn oversized_window_branch_rejects_before_sequence_projection() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    for window in ["order by i", ""] {
        let error = s
            .execute_one(&format!(
                "select i,i from range(997952) t(i) union all
             select nextval('s'),row_number() over({window}) from range(2049) t(i) where i>=0"
            ))
            .unwrap_err();
        assert_eq!(error, "UNION ALL row limit");
    }
    scalar(&mut s, "select nextval('s')", 1);
}

#[test]
fn union_branches_keep_separate_sequence_vectors() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let result = s
        .execute_one("select nextval('s'),nextval('s') from (select 1 union all select 2) t")
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![BigInt(1), BigInt(2)], vec![BigInt(3), BigInt(4)]]
    );
    scalar(&mut s, "select currval('s')", 4);
}

#[test]
fn window_sequence_limits_distinguish_pushed_and_streaming_pages() {
    for (n, clause, first, second, rank, current) in [
        (3, "limit 1", 1, 2, 1, 2),
        (3, "order by r desc limit 1", 3, 6, 3, 6),
        (6000, "limit 1 offset 1", 2, 2050, 2, 4096),
        (6000, "limit (select 1)", 1, 2049, 1, 4096),
        (6000, "where nextval('s')>0 limit 1", 2049, 2050, 1, 2050),
        (6000, "qualify nextval('s')>0 limit 1", 2049, 2050, 1, 2050),
    ] {
        let mut s = Session::default();
        s.execute("create sequence s").unwrap();
        let result = s
            .execute_one(&format!(
                "select nextval('s'),nextval('s'),row_number() over() r from range({n}) {clause}"
            ))
            .unwrap();
        assert_eq!(
            result.rows,
            [vec![
                BigInt(first),
                BigInt(second),
                pointer::Value::Int(rank)
            ]],
            "{clause}"
        );
        scalar(&mut s, "select currval('s')", current);
    }
}

#[test]
fn qualify_preserves_vector_boundaries_and_global_ranks() {
    for window in ["", "order by i"] {
        let mut s = Session::default();
        s.execute("create sequence s").unwrap();
        let result = s
            .execute_one(&format!(
                "select nextval('s'),nextval('s'),row_number() over({window}) r
             from range(6000) t(i) qualify r>2047 limit 2"
            ))
            .unwrap();
        assert_eq!(
            result.rows,
            [
                vec![BigInt(1), BigInt(2), pointer::Value::Int(2048)],
                vec![BigInt(3), BigInt(4), pointer::Value::Int(2049)]
            ]
        );
        scalar(&mut s, "select currval('s')", 4);
    }
}

#[test]
fn sequence_columns_restart_at_vector_boundaries() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let output = s
        .execute_one("select nextval('s'), nextval('s'), currval('s') from range(2051)")
        .unwrap();
    assert_eq!(output.rows[0], [BigInt(1), BigInt(2049), BigInt(4096)]);
    assert_eq!(
        output.rows[2047],
        [BigInt(2048), BigInt(4096), BigInt(4096)]
    );
    assert_eq!(
        output.rows[2048],
        [BigInt(4097), BigInt(4100), BigInt(4102)]
    );
    scalar(&mut s, "select currval('s')", 4102);
}

#[test]
fn sequence_columns_use_the_surviving_vector() {
    for (clause, first, second, current) in [
        ("where nextval('s') > 0 limit 2", 2049, 2051, 2052),
        ("limit 2", 1, 3, 4),
        ("limit 2 offset 1", 2, 2050, 4096),
        ("limit (select 2)", 1, 2049, 4096),
    ] {
        let mut s = Session::default();
        s.execute("create sequence s").unwrap();
        let output = s
            .execute_one(&format!(
                "select nextval('s'), nextval('s') from range(6000) {clause}"
            ))
            .unwrap();
        assert_eq!(
            output.rows,
            [
                vec![BigInt(first), BigInt(second)],
                vec![BigInt(first + 1), BigInt(second + 1)]
            ],
            "{clause}"
        );
        scalar(&mut s, "select currval('s')", current);
    }
}

#[test]
fn sequence_columns_follow_qualify_and_preserve_ranks() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let output = s
        .execute_one(
            "select nextval('s'),nextval('s'),row_number() over() r from range(3) qualify r>1",
        )
        .unwrap();
    assert_eq!(
        output.rows,
        [
            vec![BigInt(1), BigInt(3), pointer::Value::Int(2)],
            vec![BigInt(2), BigInt(4), pointer::Value::Int(3)],
        ]
    );
    scalar(&mut s, "select currval('s')", 4);
}

#[test]
fn scoped_sequence_binds_before_execution_and_respects_folded_limits() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let cte = "with x as (select nextval('s') a)";
    assert!(
        s.execute_one(&format!("{cte} select missing from x"))
            .is_err()
    );
    assert!(
        s.execute_one(&format!("{cte} select a from x limit (1-1)"))
            .unwrap()
            .rows
            .is_empty()
    );
    scalar(
        &mut s,
        &format!("{cte} select nextval('s') limit (select a from x)"),
        2,
    );
    scalar(&mut s, "select currval('s')", 2);
}

#[test]
fn recursive_scalar_sequence_refreshes_each_iteration() {
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let result = s
        .execute_one(
            "with recursive x(i) as
        (select 1::bigint union all select i+(select nextval('s')) from x where i < 4)
        select i from x",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![BigInt(1)], vec![BigInt(2)], vec![BigInt(4)]]
    );
}

#[test]
fn quoted_csv_cte_preserves_hidden_sequence_order() {
    let mut s = Session::with_csv_reader(|_| Ok("id,name\n2,\"Bob,B\"\n1,Ada\n".into()));
    s.execute("create sequence s").unwrap();
    let result = s
        .execute_one(
            "with x as (select * from read_csv('people.csv'))
        select name from x order by nextval('s') desc",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![pointer::Value::Text("Ada".into())],
            vec![pointer::Value::Text("Bob,B".into())]
        ]
    );
    scalar(&mut s, "select currval('s')", 2);
}

#[test]
fn sequence_cte_respects_seeded_filter_boundaries() {
    use pointer::Value::Real;
    for (hint, page, expected, next) in [
        ("", "", vec![vec![BigInt(1), Real(0.9107525869365474)]], 2),
        (
            "materialized",
            "",
            vec![vec![BigInt(3), Real(0.9892476208822552)]],
            4,
        ),
        (
            "",
            "limit 2",
            vec![
                vec![BigInt(1), Real(0.07603062320814813)],
                vec![BigInt(2), Real(0.14253815035047324)],
            ],
            3,
        ),
    ] {
        let mut s = Session::default();
        s.execute("set threads=1; select setseed(-0.7); create sequence s")
            .unwrap();
        let rows = s
            .execute_one(&format!(
                "with x as {hint} (select nextval('s') a,random() b from range(3) {page})
             select * from x where random()>0.2"
            ))
            .unwrap()
            .rows;
        assert_eq!(rows, expected, "{hint} {page}");
        scalar(&mut s, "select nextval('s')", next);
    }
}

#[test]
fn outer_limit_bounds_filtered_sequence_cte_projection() {
    use pointer::Value::Real;
    for (consumer, page, next) in [
        ("*", "limit 1", 2),
        ("*", "limit 1 offset 0", 2),
        ("distinct *", "limit 1", 4),
    ] {
        let mut s = Session::default();
        s.execute("set threads=1; select setseed(-0.7); create sequence s")
            .unwrap();
        let rows = s
            .execute_one(&format!(
                "with x as (select nextval('s') a, random() b from range(3))
                 select {consumer} from x where random()>0 {page}"
            ))
            .unwrap()
            .rows;
        assert_eq!(
            rows,
            [vec![BigInt(1), Real(0.9107525869365474)]],
            "{consumer} {page}"
        );
        assert_eq!(
            s.execute_one("select nextval('s'), random()").unwrap().rows,
            [vec![BigInt(next), Real(0.7634862541752614)]],
            "{consumer} {page}"
        );
    }
}

#[test]
fn sequence_filter_does_not_change_window_or_aggregate_inputs() {
    for (expr, expected) in [
        ("row_number() over()", vec![vec![pointer::Value::Int(3)]]),
        ("count(*)", vec![]),
    ] {
        let mut s = Session::default();
        s.execute("set threads=1; select setseed(-0.7); create sequence s")
            .unwrap();
        let result = s
            .execute_one(&format!(
                "with x as (select nextval('s') a, random() b, {expr} v from range(3))
             select v from x where random()>0.2"
            ))
            .unwrap();
        assert_eq!(result.rows, expected);
    }
}

#[test]
fn schema_only_cte_does_not_reserve_filter_stream() {
    let mut s = Session::default();
    s.execute("set threads=1; select setseed(-0.7); create sequence s")
        .unwrap();
    let result = s
        .execute_one(
            "with x as materialized (select nextval('s') a, random() b)
        select * from x where random()>0.2 limit (1-1) offset 'bad'",
        )
        .unwrap();
    assert!(result.rows.is_empty());
    assert_eq!(
        s.execute_one("select nextval('s'), random()").unwrap().rows,
        [vec![BigInt(1), pointer::Value::Real(0.07603062320814813)]]
    );
}

#[test]
fn materialized_sequence_filter_stream_follows_blocking_consumer() {
    use pointer::Value::Real;
    let first = vec![BigInt(1), Real(0.07603062320814813)];
    let second = vec![BigInt(2), Real(0.14253815035047324)];
    let third = vec![BigInt(3), Real(0.5239738264675857)];
    for (suffix, expected) in [
        ("limit (select 2)", vec![first.clone(), second.clone()]),
        ("offset (select 1)", vec![second.clone(), third.clone()]),
        ("order by a", vec![first, second, third]),
        ("limit 1", vec![vec![BigInt(3), Real(0.9892476208822552)]]),
    ] {
        let mut s = Session::default();
        s.execute("set threads=1; select setseed(-0.7); create sequence s")
            .unwrap();
        let rows = s
            .execute_one(&format!(
                "with x as materialized (select nextval('s') a, random() b from range(3))
             select * from x where random()>0.2 {suffix}"
            ))
            .unwrap()
            .rows;
        assert_eq!(rows, expected, "{suffix}");
        scalar(&mut s, "select nextval('s')", 4);
    }
}

#[test]
fn inline_sequence_filter_keeps_ranks_and_skips_discarded_draws() {
    use pointer::Value::{Int, Real};
    for (item, tail, value) in [
        ("row_number() over() r", "where i>0", Int(3)),
        ("*", "where i>0 order by a", BigInt(3)),
    ] {
        let mut s = Session::default();
        s.execute("set threads=1; select setseed(-0.7); create sequence s")
            .unwrap();
        let rows = s
            .execute_one(&format!(
                "with x as (select nextval('s') a, random() b, {item} from range(5) t(i) {tail})
             select *, (select 42) from x where random()>0.2"
            ))
            .unwrap()
            .rows;
        assert_eq!(
            rows,
            [vec![BigInt(1), Real(0.9107525869365474), value, Int(42)]]
        );
        scalar(&mut s, "select nextval('s')", 2);
    }
}

#[test]
fn global_cte_filters_after_aggregation_before_sequence_projection() {
    for (hint, predicate, expected, next) in [
        ("", "random()>0.2", vec![], 4),
        ("not materialized", "random()>0.2", vec![], 4),
        ("materialized", "random()>0.2", vec![], 5),
        (
            "",
            "random()>0",
            vec![vec![pointer::Value::HugeInt(6), BigInt(4), BigInt(3)]],
            5,
        ),
    ] {
        let mut s = Session::default();
        s.execute("set threads=1; select setseed(-0.7); create sequence s")
            .unwrap();
        let result = s
            .execute_one(&format!(
                "with x as {hint} (select sum(nextval('s')) total, nextval('s') a, count(*) c
             from range(3)) select total, a, c from x where {predicate}"
            ))
            .unwrap();
        assert_eq!(result.rows, expected, "{hint} {predicate}");
        scalar(&mut s, "select nextval('s')", next);
    }
}

#[test]
fn global_cte_preserves_seeded_projection_stream_on_rejected_row() {
    let mut s = Session::default();
    s.execute("set threads=1; select setseed(-0.7); create sequence s")
        .unwrap();
    let rows = s.execute_one(
        "with x as (select nextval('s') a, random() b, count(*) c from range(3) t(i) where i>=0)
         select * from x where random()>0.2"
    ).unwrap().rows;
    assert!(rows.is_empty());
    assert_eq!(
        s.execute_one("select nextval('s'), random()").unwrap().rows,
        [vec![BigInt(1), pointer::Value::Real(0.7634862541752614)]]
    );
}

#[test]
fn ordered_cte_filters_after_ranking_but_before_inline_draws() {
    use pointer::Value::{Int, Real};
    for hint in ["", "not materialized", "materialized"] {
        let materialized = hint == "materialized";
        let draw = if materialized { 3 } else { 1 };
        let random = if materialized {
            0.9892476208822552
        } else {
            0.9107525869365474
        };
        for (expr, value, next, stream) in [
            ("nextval('s')", BigInt(draw), draw + 1, 0.9107525869365474),
            ("1::bigint", BigInt(1), 1, 0.9107525869365474),
            ("random()", Real(random), 1, 0.7634862541752614),
        ] {
            let mut s = Session::default();
            s.execute("set threads=1; select setseed(-0.7); create sequence s")
                .unwrap();
            let sql = format!(
                "with x as {hint} (select {expr} a,row_number() over(order by i desc) r
                 from range(3) t(i)) select * from x where random()>0.2"
            );
            assert_eq!(
                s.execute_one(&sql).unwrap().rows,
                [vec![value, Int(3)]],
                "{sql}"
            );
            assert_eq!(
                s.execute_one("select nextval('s'),random()").unwrap().rows,
                [vec![BigInt(next), Real(stream)]],
                "{sql}"
            );
        }
    }
}

#[test]
fn ordered_window_keeps_source_rows_aligned_through_qualify_and_outer_sort() {
    use pointer::Value::Int;
    let mut s = Session::default();
    s.execute("create sequence s").unwrap();
    let result = s
        .execute_one(
            "select i,nextval('s'),row_number() over(order by i desc) r
         from range(4) t(i) qualify r>2 order by i",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![BigInt(0), BigInt(2), Int(4)],
            vec![BigInt(1), BigInt(1), Int(3)],
        ]
    );
    scalar(&mut s, "select nextval('s')", 3);
}

#[test]
fn ordered_rank_keeps_peers_and_stable_ties_across_permutation_cycles() {
    use pointer::Value::Int;
    let mut s = Session::default();
    let result = s
        .execute_one("select i,rank() over(order by i%2 desc) r from range(6) t(i)")
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![BigInt(1), Int(1)],
            vec![BigInt(3), Int(1)],
            vec![BigInt(5), Int(1)],
            vec![BigInt(0), Int(4)],
            vec![BigInt(2), Int(4)],
            vec![BigInt(4), Int(4)],
        ]
    );
}

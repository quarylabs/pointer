use pointer::{
    Session,
    Value::{BigInt, Bool, Int, Null, Text},
};

#[test]
fn from_first_variable_pages_report_created_rows() {
    use pointer::Value::BigInt;
    let mut db = Session::default();
    db.execute(
        "create table src as from range(5) r(i); set variable n=2;
                set variable skip=(from src select i order by i limit 1 offset $n)",
    )
    .unwrap();
    let created = db.execute_one("create table page as from src select i order by i desc offset getvariable('skip') limit $n").unwrap();
    assert_eq!(created.names, ["Count"]);
    assert_eq!(created.rows, [[BigInt(2)]]);
    assert_eq!(
        db.execute_one("from page order by i desc").unwrap().rows,
        [[BigInt(2)], [BigInt(1)]]
    );
    let empty = db
        .execute_one("create table empty_page as from src order by i limit $n offset 5")
        .unwrap();
    assert_eq!(empty.rows, [[BigInt(0)]]);
    db.execute_one("prepare p as from src order by i limit $n offset $skip")
        .unwrap();
    assert_eq!(
        db.execute_one("execute p").unwrap().rows,
        [[BigInt(2)], [BigInt(3)]]
    );
}

#[test]
fn skipped_ctas_binds_but_does_not_evaluate_page_counts() {
    let mut db = Session::default();
    db.execute("create table t as select 1 as i; set variable bad='bad'")
        .unwrap();
    for source in [
        "from t order by i limit $bad::int offset 1",
        "from t select i order by i limit 1 offset getvariable('bad')::int",
    ] {
        let skipped = db
            .execute_one(&format!("create table if not exists t as {source}"))
            .unwrap();
        assert_eq!(skipped.names, ["Count"]);
        assert!(skipped.rows.is_empty());
        assert!(db.execute_one(source).is_err());
    }
    assert!(
        db.execute_one("create table if not exists t as from t limit missing")
            .is_err()
    );
    assert_eq!(db.execute_one("from t").unwrap().rows, [[Int(1)]]);
}

#[test]
fn wide_page_counts_before_insert_clauses() {
    let mut db = Session::default();
    db.execute_one("create table t(i int primary key)").unwrap();
    for suffix in ["returning i", "on conflict do nothing"] {
        db.execute_one(&format!(
            "insert into t select 1 offset 2147483648 {suffix}"
        ))
        .unwrap();
    }
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
    assert_eq!(
        db.execute_one("insert into t select 1 limit 2147483648 returning i")
            .unwrap()
            .rows,
        [[Int(1)]]
    );
}

#[test]
fn page_counts_resolve_variables_before_sorting_and_slicing() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (3),(1),(4),(2); set variable n=1")
        .unwrap();
    for clause in ["limit $n+1 offset getvariable('n')", "offset $n limit 2"] {
        for projection in ["*", "i"] {
            let sql = format!("select {projection} from t order by i {clause}");
            assert_eq!(db.execute_one(&sql).unwrap().rows, [[Int(2)], [Int(3)]]);
        }
    }
    assert_eq!(
        db.execute_one("select 1 offset getvariable('missing')")
            .unwrap()
            .rows,
        [[Int(1)]]
    );
    assert!(db.execute_one("select 1 offset -$n").is_err());
}

#[test]
fn query_assignments_see_pending_transaction_edits() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1); begin;
         insert into t values (2); update t set i=3 where i=2;
         set variable saved = (select i from t where i>1); rollback",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select i, $saved from t").unwrap().rows,
        [[Int(1), Int(3)]]
    );
}

#[test]
fn returning_and_qualify_use_statement_variables() {
    let mut db = Session::default();
    let out = db
        .execute(
            "create table t(i int); set variable n=2;
             insert into t values (1), (2) returning i + $n;
             set variable picked = (select i from t qualify row_number() over (order by i) = getvariable('n'));
             select $picked",
        )
        .unwrap();
    assert_eq!(out[2].rows, [[Int(3)], [Int(4)]]);
    assert_eq!(out[4].rows, [[Int(2)]]);
}

#[test]
fn variable_patterns_work_in_like_operators_and_functions() {
    let mut db = Session::default();
    let out = db
        .execute(
            "set variable pattern = 'a_%';
             select 'ABC' ilike getvariable('pattern'), 'A_' like $pattern;
             set variable pattern = 'a!_%';
             select like_escape('abc', $pattern, '!'), ilike_escape('A_bc', $pattern, '!')",
        )
        .unwrap();
    assert_eq!(out[1].rows, [[Bool(true), Bool(false)]]);
    assert_eq!(out[3].rows, [[Bool(false), Bool(true)]]);
}

#[test]
fn describe_preserves_float_variable_defaults() {
    let mut db = Session::default();
    db.execute_one("set variable n=0.1::float").unwrap();
    assert!(
        db.execute_one("create table bad(x double default $n)")
            .is_err()
    );
    db.execute("create table t(x double default getvariable('n')); insert into t values(default)")
        .unwrap();
    assert!(
        db.execute_one("alter table t alter x set default $n")
            .is_err()
    );
    let desc = db.execute_one("describe t").unwrap();
    assert_eq!(desc.rows[0][4], Text("getvariable('n')".into()));
    let result = db.execute_one("select x = $n::double from t").unwrap();
    assert_eq!(result.rows, [[Bool(true)]]);
}

#[test]
fn batch_resolves_each_statement_once_in_order() {
    let mut db = Session::default();
    let out = db
        .execute(
            "SET VARIABLE x = abs(-3) * 2;
        SET VARIABLE key TO 'X';
        SET VARIABLE saved = getvariable(getvariable('key'));
        SET VARIABLE X = getvariable('x') + 1;
        SELECT getvariable('saved'), getvariable('x'), getvariable('X') > 5;
        SET VARIABLE x = 'duck';
        SELECT getvariable('x');
        RESET VARIABLE X;
        SELECT getvariable('x'), getvariable('missing'), getvariable(NULL);
        RESET VARIABLE missing",
        )
        .unwrap();
    assert_eq!(out[4].rows, [[Int(6), Int(7), Bool(true)]]);
    assert_eq!(out[6].rows, [[Text("duck".into())]]);
    assert_eq!(out[8].rows, [[Null, Null, Null]]);
}

#[test]
fn connections_share_tables_but_not_variables() {
    let mut db = Session::default();
    db.execute(
        "create table t as select range::int as i from range(4);
        set variable n = 2",
    )
    .unwrap();
    let mut other = db.connect();
    assert_eq!(
        other.execute_one("select getvariable('n')").unwrap().rows,
        [[Null]]
    );
    other
        .execute("begin; set variable n = 1; rollback")
        .unwrap();
    let sql = "select i * getvariable('n') from t where i < getvariable('n') order by 1";
    assert_eq!(db.execute_one(sql).unwrap().rows, [[Int(0)], [Int(2)]]);
    assert_eq!(other.execute_one(sql).unwrap().rows, [[Int(0)]]);
    db.execute_one("reset variable n").unwrap();
    assert_eq!(other.execute_one(sql).unwrap().rows, [[Int(0)]]);
}

#[test]
fn assignment_reads_transaction_snapshot_and_checks_cardinality() {
    let mut db = Session::default();
    let out = db
        .execute(
            "begin; create table t(i int); insert into t values (7), (8);
        set variable x = (select min(i) from t);
        set variable y = (select i from t where i < 0);
        rollback; select getvariable('x'), getvariable('y')",
        )
        .unwrap();
    assert_eq!(out[6].rows, [[Int(7), Null]]);
    for sql in [
        "set variable x = (values (1), (2))",
        "set variable x = (select 1,2)",
        "set variable x = cast('bad' as int)",
        "set variable x = 1; reset variable x",
        "select getvariable(range) from range(2)",
        "select 1 qualify getvariable(row_number() over ()::varchar) is null",
        "set variable x = 1, 2",
        "set bogus = 1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select getvariable('x')").unwrap().rows,
        [[Int(7)]]
    );
}

#[test]
fn shorthand_distinguishes_missing_from_explicit_null() {
    let mut db = Session::default();
    let out = db
        .execute(
            "$x := 4; $a1 := $x * 3; select $A1, getvariable('x');
        set variable x = null; select $x; reset variable x",
        )
        .unwrap();
    assert_eq!(out[2].rows, [[Int(12), Int(4)]]);
    assert_eq!(out[4].rows, [[Null]]);
    assert!(
        db.execute_one("select $x")
            .unwrap_err()
            .contains("Values were not provided")
    );
    assert!(db.execute_one("select $1").is_err());
}

#[test]
fn settings_and_user_variables_are_separate() {
    let mut db = Session::default();
    let out = db.execute(r#"set threads=2; set variable threads = current_setting('threads')+1;
        set variable "My Var" = a.b.c; select getvariable('my var'), getvariable('threads'), current_setting('threads');
        set variable threads = default; select getvariable('threads')"#).unwrap();
    assert_eq!(out[3].rows, [[Text("a.b.c".into()), Int(3), Int(2)]]);
    assert_eq!(out[5].rows, [[Null]]);
}

#[test]
fn typed_nulls_keep_their_column_types() {
    let mut db = Session::default();
    let out = db
        .execute(
            "set variable x = NULL::VARCHAR;
        set variable y = (select 'duck' where false);
        create table t as select getvariable('x') as a, $y as b;
        insert into t values ('duck', 'goose'); select * from t where a is not null",
        )
        .unwrap();
    assert_eq!(out[4].rows, [[Text("duck".into()), Text("goose".into())]]);
}

#[test]
fn limits_resolve_at_statement_start() {
    let mut db = Session::default();
    let out = db
        .execute(
            "set variable n=2; select 1 from range(3) limit $n;
        set variable n=0; select 1 limit getvariable('n')",
        )
        .unwrap();
    assert_eq!(out[1].rows, [[Int(1)], [Int(1)]]);
    assert!(out[3].rows.is_empty());
    assert!(db.execute_one("select 1 limit $missing").is_err());
    assert!(db.execute("set variable n=-1; select 1 limit $n").is_err());
}

#[test]
fn limits_accept_parentheses_and_either_operand_order() {
    let mut db = Session::default();
    db.execute_one("set variable n=1").unwrap();
    for limit in ["(getvariable('n')) + 1", "1 + $n", "($n + 1)"] {
        let sql = format!("select 1 from range(4) limit {limit}");
        assert_eq!(db.execute_one(&sql).unwrap().rows.len(), 2);
    }
}

#[test]
fn limits_convert_numbers_before_checking_the_sign() {
    let mut db = Session::default();
    let out = db
        .execute("set variable n=2::double; select 1 from range(4) limit $n")
        .unwrap();
    assert_eq!(out[1].rows.len(), 2);
    assert!(
        db.execute("set variable n=-2::double; select 1 limit $n")
            .is_err()
    );
}

#[test]
fn named_parameters_default_to_session_values_at_execution() {
    let mut db = Session::default();
    let out = db.execute("set variable n=2; set variable m=7;
        prepare p as select $n, $m, getvariable('n');
        execute p; execute p(n := getvariable('m')); set variable m=9; execute p(m := $n); execute p").unwrap();
    assert_eq!(out[3].rows, [[Int(2), Int(7), Int(2)]]);
    assert_eq!(out[4].rows, [[Int(7), Int(7), Int(2)]]);
    assert_eq!(out[6].rows, [[Int(2), Int(2), Int(2)]]);
    assert_eq!(out[7].rows, [[Int(2), Int(9), Int(2)]]);
    db.execute(r#"reset variable n; set variable "1"=5; prepare q as select $1"#)
        .unwrap();
    assert!(db.execute_one("execute p").is_err());
    assert!(db.execute_one("execute q").is_err());
}

#[test]
fn defaults_use_the_writer_not_the_creator() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "set variable x = 10;
        create table t(i int, a int default getvariable('X'), b int default getvariable('x') + 1);
        set variable x = 20;
        insert into t(i) values (1);
        begin; insert into t values (2, default, default);
        set variable x = 30; update t set a=default where i=1; commit",
    )
    .unwrap();
    let mut other = db.connect();
    other
        .execute(
            "insert into t(i) values (3); set variable x=40;
        insert into t(i) select 4",
        )
        .unwrap();
    drop(other);
    db.execute(
        "insert into t values(5, null, default);
        reset variable x; insert into t(i) values (6); set variable x=50",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute(
        "insert into t(i) values (7); set variable x=60;
        insert into t values(8, default, default)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("from t order by i").unwrap().rows,
        [
            [Int(1), Int(30), Int(21)],
            [Int(2), Int(20), Int(21)],
            [Int(3), Null, Null],
            [Int(4), Int(40), Int(41)],
            [Int(5), Null, Int(31)],
            [Int(6), Null, Null],
            [Int(7), Null, Null],
            [Int(8), Int(60), Int(61)]
        ]
    );
}

#[test]
fn altered_defaults_backfill_once_and_rebind_on_conflict_and_execute() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int primary key, v int);
        insert into t values(1,0); set variable x=3;
        alter table t alter v set default getvariable('x');
        alter table t add column b int default getvariable('x');
        prepare p as insert into t(i) values (2);
        set variable x=4; execute p;
        set variable x=5; insert into t values(1,0,0) on conflict(i) do update set v=default;
        alter table t alter v drop default;
        insert into t(i) values (3)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("from t order by i").unwrap().rows,
        [
            [Int(1), Int(5), Int(3)],
            [Int(2), Int(4), Int(4)],
            [Int(3), Null, Int(5)]
        ]
    );
}

#[test]
fn variable_default_casts_are_checked_on_use_without_partial_writes() {
    let mut db = Session::default();
    db.execute(
        "set variable x='bad'; create table t(i int default getvariable('x'));
        insert into t values (1)",
    )
    .unwrap();
    assert!(db.execute_one("insert into t values(2),(default)").is_err());
    assert!(db.execute_one("update t set i=default").is_err());
    db.execute("set variable x='42'; insert into t values(default)")
        .unwrap();
    assert_eq!(
        db.execute_one("from t order by i").unwrap().rows,
        [[Int(1)], [Int(42)]]
    );
}

#[test]
fn default_conditional_binds_with_the_writer_type() {
    let mut db = Session::default();
    db.execute(
        "set variable n='abc';
        create table t(i int default coalesce(getvariable('n'), 0));
        set variable n=4;
        insert into t values(default);
        reset variable n;
        insert into t values(default)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("from t order by i").unwrap().rows,
        [[Int(0)], [Int(4)]]
    );
}

#[test]
fn empty_writes_do_not_evaluate_default_casts() {
    let mut db = Session::default();
    db.execute(
        "set variable n=1;
        create table t(id int primary key, v int default cast(getvariable('n') as int));
        insert into t values (1, 1);
        set variable n='bad';
        update t set v=default where id=2;
        insert into t(id) select 2 where false",
    )
    .unwrap();
    assert!(db.execute_one("update t set v=default where id=1").is_err());
    assert!(
        db.execute_one("insert into t values(2,2) on conflict(id) do update set v=default")
            .is_err()
    );
    assert_eq!(db.execute_one("from t").unwrap().rows, [[Int(1), Int(1)]]);
}

#[test]
fn replayed_negation_preserves_wide_operand() {
    let mut db = Session::default();
    db.execute(
        "set variable n=1;
        create table t(v bigint default -(2147483648)-getvariable('n'));
        insert into t values(default)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("from t").unwrap().rows,
        [[BigInt(-2147483649)]]
    );
}

#[test]
fn infinite_defaults_never_read_the_inf_column() {
    use pointer::Value::Real;
    let mut db = Session::default();
    db.execute(
        "create table t(inf double,
        v double default coalesce(getvariable('x'),1e999),
        w double default coalesce(getvariable('x'),-1e999));
        insert into t values(3,1,2);
        update t set v=default,w=default;
        insert into t(inf) values(4)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select v,w from t").unwrap().rows,
        vec![vec![Real(f64::INFINITY), Real(f64::NEG_INFINITY)]; 2]
    );
}

#[test]
fn stored_division_uses_create_mode_but_settings_use_the_writer() {
    use pointer::Value::Real;
    let mut db = Session::default();
    db.execute(
        "set variable x=5;
        set integer_division=true;
        create table t(i double default getvariable('x')/2,
                       mode boolean default current_setting('integer_division'));
        set integer_division=false;
        insert into t values(default,default);
        alter table t alter i set default getvariable('x')/2;
        set integer_division=true;
        insert into t values(default,default)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by i").unwrap().rows,
        vec![vec![Real(2.0), Bool(false)], vec![Real(2.5), Bool(true)]]
    );
}

#[test]
fn division_and_implicit_defaults_share_the_statement_snapshot() {
    use pointer::Value::Real;
    let mut db = Session::default();
    db.execute_one(
        "create table t(q double, mode boolean default current_setting('integer_division'))",
    )
    .unwrap();
    let mut other = db.connect();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            for _ in 0..500 {
                other
                    .execute("set global integer_division=true; reset global integer_division")
                    .unwrap();
            }
        });
        for _ in 0..100 {
            let result = db
                .execute_one("insert into t(q) values (3/2) returning q, mode")
                .unwrap();
            assert!(
                matches!(
                    result.rows[0].as_slice(),
                    [Real(1.0), Bool(true)] | [Real(1.5), Bool(false)]
                ),
                "{:?}",
                result.rows
            );
        }
    });
}

#[test]
fn implicit_defaults_use_the_writing_connections_settings() {
    let mut db = Session::default();
    db.execute(
        "set threads=1; set session preserve_insertion_order=false;
        create table t(i int default current_setting('threads'),
                       p boolean default current_setting('preserve_insertion_order'))",
    )
    .unwrap();
    let mut other = db.connect();
    other
        .execute(
            "set threads=2; set session preserve_insertion_order=true;
        insert into t values(default,default)",
        )
        .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [[Int(2), Bool(true)]]
    );
    db.execute_one("update t set p=default").unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [[Int(2), Bool(false)]]
    );
}

#[test]
fn setting_defaults_bind_at_ddl_but_cast_at_write() {
    let mut db = Session::default();
    db.execute("create table t(i int default 7)").unwrap();
    for expr in [
        "current_setting('threads') like '1'",
        "coalesce(current_setting('threads'), cast(1 as varchar))",
        "current_setting('preserve_insertion_order') + 1",
        "abs(current_setting('integer_division'))",
    ] {
        for sql in [
            format!("create table bad(i int default ({expr}))"),
            format!("alter table t alter i set default ({expr})"),
        ] {
            assert!(db.execute_one(&sql).is_err(), "{sql}");
        }
    }
    assert_eq!(
        db.execute_one("insert into t values(default) returning i")
            .unwrap()
            .rows,
        [[Int(7)]]
    );
    db.execute("set threads=2; create table u(i tinyint default (current_setting('threads') + 126)); set threads=1; insert into u values(default); set threads=2").unwrap();
    assert!(db.execute_one("insert into u values(default)").is_err());
}

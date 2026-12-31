use pointer::{Session, Value};

fn cells(db: &mut Session, sql: &str) -> Vec<String> {
    db.execute_one(sql)
        .unwrap()
        .rows
        .into_iter()
        .flatten()
        .map(|v| v.to_string())
        .collect()
}

#[test]
fn definitions_validate_labels_and_keep_case() {
    let mut db = Session::default();
    for labels in ["'a','a'", "1", "'a', NULL", "'x',"] {
        assert!(
            db.execute_one(&format!("create type e as enum({labels})"))
                .is_err()
        );
    }
    db.execute("create type E as enum ('x','X','','isn''t'); create type if not exists e as enum ('other')").unwrap();
    assert!(db.execute_one("create type e as enum('x')").is_err());
    assert_eq!(
        cells(&mut db, "select 'X'::e, ''::e, 'isn''t'::e"),
        ["X", "", "isn't"]
    );
    for sql in [
        "select 'other'::e",
        "select ' x'::e",
        "select 0::e",
        "select 'a'::enum()",
        "select 'a'::enum('a','a')",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    db.execute("create type empty_type as enum(); select null::empty_type")
        .unwrap();
    assert!(db.execute_one("select ''::empty_type").is_err());
}

#[test]
fn ordinal_comparison_and_label_coercion_are_distinct() {
    let mut db = Session::default();
    db.execute(
        "create type e as enum ('z','a'); create table t (v e);
        insert into t values ('a'),(null),('z'),('a')",
    )
    .unwrap();
    assert_eq!(
        cells(&mut db, "select v, count(*) from t group by v order by v"),
        ["z", "1", "a", "2", "NULL", "1"]
    );
    assert_eq!(cells(&mut db, "select min(v) from t"), ["z"]);
    assert_eq!(
        cells(
            &mut db,
            "select 'z'::e < 'a'::e, 'z'::e < 'a', 'z'::e < 'a'::enum('a','z'), 'z'::e = 'z'::enum('a','z'), 'a'::e = 'missing'"
        ),
        ["true", "false", "false", "true", "false"]
    );
    assert_eq!(
        cells(
            &mut db,
            "select v from t union all select 'b'::enum('b') order by 1"
        ),
        ["a", "a", "b", "z", "NULL"]
    );
}

#[test]
fn casts_remap_labels_not_indices_and_preserve_nulls() {
    let mut db = Session::default();
    db.execute(
        "create type e as enum ('42','bad'); create table t as select '42'::e as v;
        insert into t values ('bad'),(null)",
    )
    .unwrap();
    let rows = db.execute_one("select v from t order by v").unwrap().rows;
    assert!(matches!(&rows[0][0],Value::Enum(e) if e.label()=="42"));
    assert_eq!(
        cells(
            &mut db,
            "select v, try_cast(v as int), try_cast(v as enum('bad')) from t order by v"
        ),
        [
            "42", "42", "NULL", "bad", "NULL", "bad", "NULL", "NULL", "NULL"
        ]
    );
    assert_eq!(
        cells(
            &mut db,
            "select '42'::e::int, '42'::e = 42, '42'::e::enum('bad','42')::varchar, try_cast('no' as e)"
        ),
        ["42", "true", "42", "NULL"]
    );
    assert!(
        db.execute_one("select try_cast('bad'::e::int as e)")
            .is_err()
    );
    assert!(
        db.execute_one("select '42'::e::enum('bad')")
            .unwrap_err()
            .contains("with value 42 can't be cast")
    );
}

#[test]
fn bad_writes_are_atomic_and_columns_keep_their_dictionary() {
    let mut db = Session::default();
    db.execute("create type e as enum ('x','y'); create table t(v e); insert into t values ('x')")
        .unwrap();
    for sql in [
        "insert into t values ('y'),('wrong')",
        "update t set v='wrong'",
        "alter table t alter v type enum('y')",
    ] {
        assert!(db.execute_one(sql).is_err());
    }
    for sql in ["drop type e", "drop type if exists e"] {
        let err = db.execute_one(sql).unwrap_err();
        assert!(err.contains(r#"table "t" depends on type "e""#), "{err}");
        assert_eq!(cells(&mut db, "select v, 'y'::e from t"), ["x", "y"]);
    }
    db.execute_one("insert into t values ('y')").unwrap();
    assert!(db.execute_one("insert into t values ('new')").is_err());
    assert_eq!(cells(&mut db, "select v from t order by v"), ["x", "y"]);
    db.execute("drop table t; drop type e; drop type if exists e; create type e as enum ('new')")
        .unwrap();
    assert_eq!(cells(&mut db, "select 'new'::e"), ["new"]);
}

#[test]
fn catalog_is_transactional_and_shared_between_connections() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("begin; create type e as enum ('x'); select 'x'::e")
        .unwrap();
    assert!(b.execute_one("select 'x'::e").is_err());
    a.execute("rollback").unwrap();
    assert!(a.execute_one("select null::e").is_err());
    a.execute("begin; create type e as enum ('x'); create table t(v e)")
        .unwrap();
    b.execute("create type e as enum ('y')").unwrap();
    assert!(a.execute_one("commit").is_err());
    assert!(a.execute_one("select * from t").is_err());
    assert_eq!(cells(&mut a, "select 'y'::e"), ["y"]);
}

#[test]
fn typed_null_does_not_mix_ordinal_and_lexical_sorting() {
    let mut db = Session::default();
    db.execute("create type e as enum('z','a')").unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select 'z'::e as v union all select 'a'::e
        union all select 'b' union all select null::int order by v limit 1"
        ),
        ["a"]
    );
}

#[test]
fn try_cast_checks_declared_types_before_evaluating_nulls() {
    let mut db = Session::default();
    db.execute("create type e as enum ('1'); create table t (v e, s varchar)")
        .unwrap();
    for sql in [
        "select try_cast(null::varchar as int)",
        "values(try_cast(null::varchar as int))",
        "select try_cast(s as int) from t",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .contains("requires an enum")
        );
    }
    db.execute_one("insert into t values(null, null)").unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select try_cast(v as int), try_cast(s as e) from t"
        ),
        ["NULL", "NULL"]
    );
}

#[test]
fn deferred_enum_condition_keeps_the_prepared_division_operator() {
    let mut db = Session::default();
    db.execute(
        "create type e as enum ('z','a'); set integer_division=true;
         prepare p as select if('z'::e < 'a'::e, 5/2, (select i from range(2) t(i)));
         set integer_division=false",
    )
    .unwrap();
    assert_eq!(cells(&mut db, "execute p"), ["2"]);
    assert_eq!(
        cells(
            &mut db,
            "select if('z'::e < 'a'::e, 5/2, (select i from range(2) t(i)))"
        ),
        ["2.5"]
    );
}

#[test]
fn deferred_enum_condition_uses_the_prepared_connections_seed() {
    let mut db = Session::default();
    db.execute(
        "set threads=1; create type e as enum ('z','a'); select setseed(0.42);
         prepare p as select if('z'::e < 'a'::e, random(), (select i from range(2) t(i)))",
    )
    .unwrap();
    assert_eq!(cells(&mut db, "execute p"), ["0.747204143391125"]);
    assert_eq!(cells(&mut db, "select random()"), ["0.44176862017860546"]);
}

#[test]
fn named_types_survive_checkpoints_and_bind_in_prepared_arguments() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create type mood as enum ('z','a');
                create table t(v mood default 'z'::mood);
                insert into t values ('a'), (null), ('z')",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    assert!(
        db.execute_one("drop type mood")
            .unwrap_err()
            .contains("depends on type")
    );
    db.execute(
        "set variable m = 'a'::mood;
                prepare p as select v from t where v <= $1::mood order by v",
    )
    .unwrap();
    assert_eq!(
        cells(&mut db, "execute p(getvariable('m')::mood)"),
        ["z", "a"]
    );
    assert_eq!(
        cells(&mut db, "select v from t order by v"),
        ["z", "a", "NULL"]
    );
    assert!(db.execute_one("execute p('bad'::mood)").is_err());
}

#[test]
fn dependencies_follow_names_not_equal_dictionaries() {
    let mut db = Session::default();
    db.execute(
        "create type e as enum ('x'); create type f as enum ('x');
                create table t(v e, i int); create table u(v enum('x'));
                create table copy_t as select 'x'::e as v;
                drop type f; alter table t rename to renamed",
    )
    .unwrap();
    assert!(
        db.execute_one("drop type e")
            .unwrap_err()
            .contains("renamed")
    );
    db.execute("alter table renamed drop column v; drop type e")
        .unwrap();
    assert_eq!(cells(&mut db, "select v from copy_t"), ["x"]);
}

#[test]
fn concurrent_dependency_changes_cannot_orphan_a_table() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create type e as enum('x'); begin; drop type e")
        .unwrap();
    b.execute_one("create table t(v e)").unwrap();
    assert!(a.execute_one("commit").is_err());
    b.execute("insert into t values ('x'); drop table t")
        .unwrap();
    a.execute("begin; create table u(v e)").unwrap();
    b.execute("drop type e; create type e as enum ('y')")
        .unwrap();
    assert!(a.execute_one("commit").is_err());
    assert!(b.execute_one("select * from u").is_err());
    assert_eq!(cells(&mut b, "select 'y'::e"), ["y"]);
}

#[test]
fn between_uses_one_domain_for_both_bounds() {
    let mut db = Session::default();
    db.execute_one("create type e as enum ('z','a')").unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select 'a'::e between 'z'::e and 'zz'::varchar,
        'z'::e between 'a'::e and 'zz', 'z'::e between 'a'::e and 'zz'::enum('zz'),
        'z'::e between 'a'::e and 'z'::e"
        ),
        ["false", "true", "true", "false"]
    );
}

#[test]
fn named_enum_conditions_prune_scalar_inputs_after_resolution() {
    let mut db = Session::default();
    let rows = db
        .execute(
            "create type e as enum ('a','1');
         select if('a'::e='a', 1, (select i from range(2) t(i))),
                case 'a'::e when 'a' then 2 else (select i from range(2) t(i)) end,
                coalesce('1'::e::int, (select 2147483647+1)),
                coalesce(1, (select 2147483647+1), '1'::e::int);
         prepare p as select if('a'::e='a', ?, (select i from range(2) t(i)))",
        )
        .unwrap();
    assert_eq!(
        rows[1].rows[0]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["1", "2", "1", "1"]
    );
    assert_eq!(cells(&mut db, "execute p(42)"), ["42"]);
    for (expr, error) in [
        ("if('a'::e='a', 1, (select missing))", "unknown column"),
        ("if('a'::e='a', 1, (select 'a'::e+1))", "explicit cast"),
        (
            "case 'a'::e when 'a' then 1 else (select 1 from missing) end",
            "unknown table",
        ),
        ("if('a'::e='a', 1, (select 1::badtype))", "unsupported type"),
        ("if('a'::e='a', 1, (select 1,2))", "one column"),
        (
            "coalesce('1'::e::int, (select missing+1))",
            "unknown column",
        ),
        (
            "coalesce('1'::e::int, (select i from range(2) t(i)))",
            "More than one row",
        ),
        (
            "if('a'::e='1', 1, (select i from range(2) t(i)))",
            "More than one row",
        ),
    ] {
        assert!(
            db.execute_one(&format!("select {expr}"))
                .unwrap_err()
                .contains(error),
            "{expr}"
        );
    }
}

#[test]
fn inline_enum_conditions_skip_unused_scalar_branches() {
    let mut db = Session::default();
    assert_eq!(
        cells(
            &mut db,
            "select case 'a'::enum('a','b') when 'a' then 1
            else (select i from range(2) t(i)) end"
        ),
        ["1"]
    );
}

#[test]
fn enum_constants_wait_for_catalog_resolution_in_scalar_queries() {
    let mut db = Session::default();
    db.execute_one("create type e as enum ('a','b')").unwrap();
    assert!(
        db.execute_one(
            "select coalesce('a'::enum('a','b'),
            (select abs('b'::enum('a','b'))), 'a'::e)"
        )
        .is_err()
    );
    assert_eq!(
        cells(
            &mut db,
            "select case 'a'::e when 'a' then (select 'b'::e) end,
            coalesce('a'::e, (select 'b'::e)), (select 'a'::e) < 'b'::e"
        ),
        ["b", "a", "true"]
    );
}

#[test]
fn ordering_numbers_against_enums_requires_an_explicit_cast() {
    let mut db = Session::default();
    db.execute("create type e as enum ('2','1'); create table t(v e)")
        .unwrap();
    for sql in [
        "select '1'::e < 2",
        "select 2 > '1'::e",
        "select NULL::e <= 1::double",
        "select v >= 0 from t",
        "select '1'::e < true",
        "select case '1'::e when < 2 then 1 else 0 end",
        "select case v when 1 then 1 when >= 2 then 2 end from t",
        "select v < 2 from (values ('1'::e),(2)) t(v)",
        "select 2 > v from (select '1'::e v union all select 2) t",
        "select '1'::e between 0 and 2",
        "select '1'::e between '0' and 2",
        "select 1 between '0' and '2'::e",
    ] {
        assert!(
            db.execute_one(sql).unwrap_err().contains("explicit cast"),
            "{sql}"
        );
    }
    assert_eq!(
        cells(
            &mut db,
            "select '1'::e = 1, '1'::e <> 2, '1'::e::integer < 2,
            '1'::e::integer between 0 and 2, '1'::e < '2'::e"
        ),
        ["true", "true", "true", "true", "false"]
    );
}

#[test]
fn scalar_membership_coerces_enum_labels_regardless_of_candidate_order() {
    let mut db = Session::default();
    db.execute_one("create type e as enum ('01','03')").unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select '01'::e in (2,'1'), '01'::e in ('1',2),
            '03'::e in (2,'1'), '01'::e in ('1'), 1 in ('01'::e)"
        ),
        ["true", "true", "false", "false", "true"]
    );
    for sql in ["select '01'::e in [2,'1']", "select '01'::e in (select 1)"] {
        assert!(db.execute_one(sql).is_err());
    }
}

#[test]
fn membership_uses_labels_for_other_domains() {
    let mut db = Session::default();
    db.execute_one("create type e as enum ('z','a')").unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select 'z'::e in ('missing'), 'z'::e in ['missing'],
        'z'::e in (select 'missing'::varchar), 'z'::e in ('z'::enum('a','z')),
        'z'::e in (select 'z'::enum('a','z'))"
        ),
        ["false", "false", "false", "true", "true"]
    );
}

#[test]
fn narrow_integer_comparisons_use_labels_and_check_range() {
    let mut db = Session::default();
    db.execute("create type code as enum ('128','1','-128','32768')")
        .unwrap();
    assert_eq!(
        cells(
            &mut db,
            "select '1'::code = 1::tinyint, 128::smallint = '128'::code,
        '128'::code in (1::tinyint,128::smallint), try_cast('128'::code as tinyint),
        try_cast('32768'::code as smallint), -('-128'::code::tinyint)"
        ),
        ["true", "true", "true", "NULL", "NULL", "128"]
    );
    assert!(db.execute_one("select '128'::code = 1::tinyint").is_err());
    assert!(db.execute_one("select 1::tinyint::code").is_err());
    assert!(
        db.execute_one("select '1'::code between 1::tinyint and 2::smallint")
            .is_err()
    );
    assert!(db.execute_one("select 1::tinyint < '1'::code").is_err());
    assert!(db.execute_one("select '1'::code >= 1::smallint").is_err());
}

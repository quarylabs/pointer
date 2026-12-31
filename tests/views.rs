use pointer::{Session, Value::Int};

#[test]
fn view_slash_uses_creation_mode_but_current_setting_uses_reader_mode() {
    use pointer::Value::{Bool, Real};
    let mut db = Session::default();
    db.execute(
        "create view v as select 5/2 as n, current_setting('integer_division') as mode;
        set integer_division=true;
        create view w as select 5/2 as n",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from v").unwrap().rows,
        [vec![Real(2.5), Bool(true)]]
    );
    let mut reader = db.connect();
    assert_eq!(
        reader.execute_one("select * from v").unwrap().rows,
        [vec![Real(2.5), Bool(false)]]
    );
    assert_eq!(
        reader.execute_one("select * from w").unwrap().rows,
        [vec![Int(2)]]
    );
}

#[test]
fn binding_random_predicates_does_not_advance_the_reader() {
    use pointer::Value::Real;
    let mut db = Session::default();
    db.execute(
        "set threads=1; select setseed(0.42);
        create view v as select 42 as x where random()>0; describe v",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.747204143391125)]]
    );
    assert_eq!(
        db.execute_one("select * from v").unwrap().rows,
        [vec![Int(42)]]
    );
    assert_eq!(
        db.execute_one("select random()").unwrap().rows,
        [vec![Real(0.18256470778688086)]]
    );
}

#[test]
fn random_views_advance_the_readers_stream_only_when_read() {
    use pointer::Value::Real;
    let mut creator = Session::default();
    creator
        .execute("set threads=1; select setseed(0.42); create view v as select random() as x")
        .unwrap();
    let mut reader = creator.connect();
    reader.execute("select setseed(0.42); describe v").unwrap();
    let first = [vec![Real(0.747204143391125)]];
    assert_eq!(reader.execute_one("select * from v").unwrap().rows, first);
    assert_eq!(
        reader.execute_one("select * from v").unwrap().rows,
        [vec![Real(0.44176862017860546)]]
    );
    assert_eq!(creator.execute_one("select random()").unwrap().rows, first);
}

#[test]
fn compact_rows_are_visible_inside_views_but_not_through_shadowing_ctes() {
    use pointer::Value::{BigInt, Text};
    let mut db = Session::default();
    db.execute(
        "create table src as select i from range(10) tbl(i);
        create table dst(i bigint, v varchar);
        insert into dst select i, concat('row', i) from src;
        create view v as select * from dst",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from v limit 1 offset 9")
            .unwrap()
            .rows,
        [vec![BigInt(9), Text("row9".into())]]
    );
    assert_eq!(
        db.execute_one("with dst(i) as (values(99)) select * from dst limit 1")
            .unwrap()
            .rows,
        [vec![Int(99)]]
    );
}

#[test]
fn views_rebind_live_sources_but_do_not_capture_caller_ctes() {
    let mut db = Session::default();
    db.execute(
        "create table t as select 1 as x;
        create view a(y) as (with t as (select x+1 as x from t) select * from t);
        create view b as select y+1 as z from a;
        insert into t values (2)",
    )
    .unwrap();
    let out = db
        .execute_one(
            "with t(x) as (values (99)), a(y) as (values (7))
        select b.z, a.y, t.x from b, a, t order by all",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Int(3), Int(7), Int(99)], vec![Int(4), Int(7), Int(99)]]
    );
    let out = db
        .execute_one("with b as (select z+1 as z from b) select * from b")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(4)], vec![Int(5)]]);
    db.execute("drop table t").unwrap();
    assert!(
        db.execute_one("with t(x) as (values (1)) select * from b")
            .is_err()
    );
    db.execute("create table t as select 8 as x").unwrap();
    assert_eq!(
        db.execute_one("select * from b").unwrap().rows,
        [vec![Int(10)]]
    );
}

#[test]
fn creation_binds_without_materializing_and_replacements_are_atomic() {
    let mut db = Session::default();
    db.execute(
        "create view v as select 1 as x;
                create view w as select x from v;
                create view if not exists v as select 2 as x;
                create view big as select * from range(1000001)",
    )
    .unwrap();
    assert!(db.execute_one("select * from big").is_err());
    for sql in [
        "create view v as select 0",
        "create or replace view if not exists v as select 0",
        "create or replace view v as select * from w",
        "create or replace view v as select * from v",
        "create or replace view v as select * from missing",
        "create or replace view v as select missing from w",
        "create or replace view v as values (missing)",
        "create or replace view v as select * from range(missing)",
        "create or replace view v(a,b) as select 1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select * from w").unwrap().rows,
        [vec![Int(1)]]
    );
    db.execute("create or replace view v as select 3 as x")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from w").unwrap().rows,
        [vec![Int(3)]]
    );
}

#[test]
fn alias_lists_duplicate_names_and_recursive_ctes() {
    let mut db = Session::default();
    db.execute(
        "create view v(first_col) as with recursive t(i) as
        (values (1) union all select i+1 from t where i<3)
        select i,i,i from t",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from v").unwrap().names,
        ["first_col", "i", "i_1"]
    );
    let out = db
        .execute_one("select a.z, b.i_1 from v a(z) join v b on a.z=b.i order by all")
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Int(1)],
            vec![Int(2), Int(2)],
            vec![Int(3), Int(3)]
        ]
    );
}

#[test]
fn views_share_the_table_namespace_but_are_read_only() {
    let mut db = Session::default();
    db.execute("create table t(i int); create view v as select 2 as i")
        .unwrap();
    for sql in [
        "create table v(i int)",
        "create table v as select 1",
        "create or replace table v(i int)",
        "create or replace table v as select 1",
        "create or replace view t as select 1",
        "alter table t rename to v",
        "alter view v rename to t",
        "drop table if exists v",
        "drop view if exists t",
        "delete from v",
        "update v set i=1",
        "insert into v values (1)",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    db.execute(
        "insert into t select * from v; alter table v rename to w;
        drop view w; drop view if exists w",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(2)]]
    );
}

#[test]
fn view_ddl_obeys_transaction_visibility_and_conflicts() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create view v as select 1; begin; alter view v rename to x")
        .unwrap();
    assert!(b.execute_one("select * from v").is_ok());
    assert!(b.execute_one("select * from x").is_err());
    a.execute("rollback; begin; alter view v rename to x; commit")
        .unwrap();
    assert!(b.execute_one("select * from x").is_ok());
    a.execute("begin; drop view x; create table t(i int)")
        .unwrap();
    b.execute("create or replace view x as select 9").unwrap();
    assert!(a.execute("commit").is_err());
    assert!(b.execute_one("select * from t").is_err());
    assert_eq!(
        a.execute_one("select * from x").unwrap().rows,
        [vec![Int(9)]]
    );
    a.execute("begin; create view y as select 2").unwrap();
    b.execute("create table y(i int)").unwrap();
    assert!(a.execute("commit").is_err());
}

#[test]
fn current_setting_is_not_frozen_at_create_time() {
    let mut db = Session::default();
    db.execute("set threads=1; create view v as select current_setting('threads'); set threads=2")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from v").unwrap().rows,
        [vec![Int(2)]]
    );
}

#[test]
fn nested_views_share_the_query_depth_limit() {
    let mut db = Session::default();
    db.execute("create view v1 as select 1").unwrap();
    for i in 2..=24 {
        db.execute_one(&format!("create view v{i} as select * from v{}", i - 1))
            .unwrap();
    }
    assert!(db.execute_one("select * from v24").is_ok());
    assert!(db.execute_one("select * from (select * from v24)").is_err());
}

#[test]
fn concurrent_replacements_cannot_publish_a_cycle() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create view x as select 1; create view y as select 2; begin")
        .unwrap();
    b.execute("begin; create or replace view y as select * from x")
        .unwrap();
    a.execute("create or replace view x as select * from y; commit")
        .unwrap();
    assert!(b.execute("commit").is_err());
    assert_eq!(
        a.execute_one("select * from x").unwrap().rows,
        [vec![Int(2)]]
    );
}

#[test]
fn renaming_a_dangling_view_does_not_require_its_source_at_commit() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); create view v as select * from t;
        drop table t; begin; alter view v rename to w; commit",
    )
    .unwrap();
    assert!(db.execute_one("alter view w rename to t").is_err());
    db.execute("create table t as select 3 as i").unwrap();
    assert_eq!(
        db.execute_one("select * from w").unwrap().rows,
        [vec![Int(3)]]
    );
}

#[test]
fn view_expansion_limit_is_shared_by_siblings_and_resets_per_statement() {
    let mut db = Session::default();
    db.execute("create view v1 as select 1 as i").unwrap();
    for i in 2..=10 {
        let prev = i - 1;
        db.execute_one(&format!(
            "create view v{i} as select a.i from v{prev} a, v{prev} b"
        ))
        .unwrap();
    }
    // v10 requires 1023 expansions. A single extra leaf fits, but a second does not.
    let fits = "select a.i from v10 a, v1 b";
    assert_eq!(db.execute_one(fits).unwrap().rows, [vec![Int(1)]]);
    for sql in [
        "with a as (select * from v10) select * from a, v1 b, v1 c",
        "create view v11 as select a.i from v10 a, v10 b",
    ] {
        assert_eq!(
            db.execute_one(sql).unwrap_err().to_string(),
            "view expansion limit exceeded"
        );
    }
    assert!(db.execute_one("select * from v11").is_err());
    assert_eq!(db.execute_one(fits).unwrap().rows, [vec![Int(1)]]);
}

#[test]
fn direct_sort_respects_view_scope_and_constrained_insert_targets() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int primary key);
        insert into t values (4), (2);
        create view top_row as select * from t order by i limit 1;
        create view local_row as with t(i) as (values (7),(6))
            select * from t order by i limit 1",
    )
    .unwrap();
    let out = db
        .execute_one(
            "with t(i) as (values (9),(8))
        select * from t order by i limit 1",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(8)]]);
    let out = db
        .execute_one(
            "with t(i) as (values (9),(8))
        select * from top_row, local_row",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(2), Int(6)]]);
    assert!(
        db.execute_one("create table top_row(i int primary key)")
            .is_err()
    );
    assert!(
        db.execute_one("insert into t select * from top_row")
            .unwrap_err()
            .contains("primary key")
    );
    db.execute_one("insert into t select * from local_row")
        .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by i").unwrap().rows,
        [vec![Int(2)], vec![Int(4)], vec![Int(6)]]
    );
}

#[test]
fn prepared_reads_recompute_view_ranks_without_caller_shadowing() {
    let mut db = Session::default();
    db.execute(
        "create table t as select 4 as i;
         create view ranked as select i, rank() over (order by i) as r from t;
         prepare p as select i from (with t(i) as (values (99)) select * from ranked) s where r = ?",
    )
    .unwrap();
    assert_eq!(db.execute_one("execute p(1)").unwrap().rows, [vec![Int(4)]]);
    db.execute_one("insert into t values (2)").unwrap();
    assert_eq!(db.execute_one("execute p(1)").unwrap().rows, [vec![Int(2)]]);
    assert_eq!(db.execute_one("execute p(2)").unwrap().rows, [vec![Int(4)]]);
    assert!(
        db.execute_one("create view bad as select rank() over (order by missing) from t")
            .is_err()
    );
}

#[test]
fn inspection_keeps_declared_view_names_and_transaction_visibility() {
    use pointer::Value::{Null, Text};
    let mut db = Session::default();
    let mut other = db.connect();
    db.execute("create table SourceTable(KeyCol int primary key, Flag bool default 2 between 1 and 3);
        insert into SourceTable(KeyCol) values (2);
        begin;
        create view LiveView(Item) as select KeyCol, Flag as Active from SourceTable where KeyCol between 1 and 3").unwrap();
    assert_eq!(
        other.execute_one("show tables").unwrap().rows,
        [vec![Text("SourceTable".into())]]
    );
    assert_eq!(
        db.execute_one("describe LIVEVIEW").unwrap().rows[0],
        [
            Text("Item".into()),
            Text("INTEGER".into()),
            Text("YES".into()),
            Null,
            Null,
            Null
        ]
    );
    assert_eq!(
        db.execute_one("describe LIVEVIEW").unwrap().rows[1][0],
        Text("Active".into())
    );
    db.execute("alter table liveview rename to NewView; commit")
        .unwrap();
    assert_eq!(
        other.execute_one("show tables").unwrap().rows,
        [
            vec![Text("NewView".into())],
            vec![Text("SourceTable".into())]
        ]
    );
    assert_eq!(
        other
            .execute_one("select item from newview where active")
            .unwrap()
            .rows,
        [vec![Int(2)]]
    );
    for sql in [
        "create table NEWVIEW as select 1",
        "alter table SourceTable rename to NEWVIEW",
        "create or replace view NewView as describe newview",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn describe_view_does_not_bind_a_shadowing_cte() {
    let mut db = Session::default();
    db.execute(
        "create view v as select 1 as Stored;
        create view info as with v as (select * from missing)
        select column_name from (describe main.v)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from info").unwrap().rows,
        [vec![pointer::Value::Text("Stored".into())]]
    );
    assert!(
        db.execute_one("create or replace view v as select * from info")
            .is_err()
    );
}

#[test]
fn describe_view_preserves_untyped_null() {
    let mut db = Session::default();
    db.execute(
        "create view v as select null as n, 'a' as s;
        create view mixed as values (1), ('a')",
    )
    .unwrap();
    let rows = db.execute_one("describe v").unwrap().rows;
    assert_eq!(rows[0][1], pointer::Value::Text("\"NULL\"".into()));
    assert_eq!(rows[1][1], pointer::Value::Text("VARCHAR".into()));
    assert!(
        db.execute_one("describe mixed")
            .unwrap_err()
            .contains("unsupported mixed")
    );
}

#[test]
fn case_only_view_rename_changes_display_name_not_lookup() {
    let mut db = Session::default();
    db.execute("create view v as select 1 as i; begin; alter view v rename to V; commit")
        .unwrap();
    assert_eq!(
        db.execute_one("show tables").unwrap().rows,
        [vec![pointer::Value::Text("V".into())]]
    );
    assert_eq!(
        db.execute_one("select i from v").unwrap().rows,
        [vec![Int(1)]]
    );
}

#[test]
fn views_supply_snapshot_rows_but_cannot_be_conflict_or_update_targets() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key, v int);
        insert into t values (1,10),(2,20),(3,30);
        create view src as select * from t;
        update t set v=src.v from src where t.id=src.id+1;
        insert into t select id+1,v from src on conflict do nothing",
    )
    .unwrap();
    for sql in [
        "insert into src values (1,0) on conflict do nothing",
        "update src set v=t.v from t where src.id=t.id",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert_eq!(
        db.execute_one("select * from src order by id")
            .unwrap()
            .rows,
        [
            vec![Int(1), Int(10)],
            vec![Int(2), Int(10)],
            vec![Int(3), Int(20)],
            vec![Int(4), Int(20)]
        ]
    );
}

#[test]
fn insertion_order_in_views_uses_the_readers_statement_snapshot() {
    use pointer::Value::Bool;
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "set global preserve_insertion_order=true;
        create view v as select current_setting('preserve_insertion_order') as p;
        set session preserve_insertion_order=false",
    )
    .unwrap();
    let sql = "select p, current_setting('preserve_insertion_order') from v";
    assert_eq!(
        db.execute_one(sql).unwrap().rows,
        [[Bool(false), Bool(false)]]
    );
    assert_eq!(
        db.connect().execute_one(sql).unwrap().rows,
        [[Bool(true), Bool(true)]]
    );
    assert_eq!(
        db.restart()
            .unwrap()
            .execute_one("select * from v")
            .unwrap()
            .rows,
        [[Bool(true)]]
    );
}

#[test]
fn views_use_reader_settings_after_creation_and_restart() {
    use pointer::Value::Null;
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "set variable x=5;
         create view v as select i, getvariable('x') as x
         from (values (1),(NULL)) t(i) order by i limit 1",
    )
    .unwrap();
    let mut other = db.connect();
    other
        .execute("set variable x=7; set default_null_order='nulls_first'")
        .unwrap();
    let sql = "select * from v";
    assert_eq!(other.execute_one(sql).unwrap().rows, [vec![Null, Int(7)]]);
    assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Int(1), Int(5)]]);
    drop(other);
    let mut db = db.restart().unwrap();
    assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Int(1), Null]]);
}

#[test]
fn projected_page_uses_the_cte_inside_a_view() {
    let mut db = Session::default();
    db.execute(
        "create table t as select 1 as i;
        create view v as with t(i) as (values (8), (7))
        select i from t order by i limit 1",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from v").unwrap().rows,
        [vec![Int(7)]]
    );
}

#[test]
fn rename_checks_dependencies_without_resolving_variables() {
    let mut db = Session::default();
    db.execute(
        "set variable x=1; create view v as select $x; reset variable x;
        alter view v rename to w",
    )
    .unwrap();
    assert!(db.execute_one("select * from w").is_err());
    db.execute_one("set variable x=2").unwrap();
    assert_eq!(
        db.execute_one("select * from w").unwrap().rows,
        [vec![Int(2)]]
    );
}

#[test]
fn view_order_by_matches_declared_window_alias_case_insensitively() {
    let mut db = Session::default();
    db.execute_one("create view v as select row_number() over () as Pos order by Pos")
        .unwrap();
    assert_eq!(
        db.execute_one("select pos from v").unwrap().rows,
        [vec![Int(1)]]
    );
}

#[test]
fn view_sort_prefers_last_explicit_alias_without_hiding_ambiguous_sources() {
    let mut db = Session::default();
    db.execute_one("create view v as select row_number() over () as Pos, 3-i as pos from range(3) t(i) order by pos").unwrap();
    assert_eq!(
        db.execute_one("select pos from v limit 1").unwrap().rows,
        [vec![Int(3)]]
    );
    assert_eq!(
        db.execute_one("select exists(select distinct i as a, i+1 as a from range(3) t(i) order by a, i+2 limit 1)").unwrap().rows,
        [vec![pointer::Value::Bool(true)]]
    );
    assert!(
        db.execute_one("select * from (values(1)) a(x), (values(2)) b(x) order by x")
            .is_err()
    );
}

#[test]
fn view_membership_subqueries_use_their_own_with_scope() {
    let mut db = Session::default();
    db.execute_one(
        "create view v as with ids(i) as (values (2))
        select i from (values (1), (2)) t(i) where i in (select i from ids)",
    )
    .unwrap();
    let out = db
        .execute_one("with ids(i) as (values (1)) select * from v")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(2)]]);
}

#[test]
fn range_view_pages_follow_snapshot_aliases_and_reader_bindings() {
    use pointer::Value::BigInt;
    let mut db = Session::default();
    db.execute(
        "set variable n=10000000;
        create view integers(Item) as select * from range(getvariable('n')) tbl(i)",
    )
    .unwrap();
    let mut other = db.connect();
    other.execute_one("set variable n=3").unwrap();
    let sql = "select * from integers limit 2 offset 2";
    db.execute_one("begin").unwrap();
    let page = db.execute_one(sql).unwrap();
    assert_eq!(page.names, ["item"]);
    assert_eq!(page.rows, [vec![BigInt(2)], vec![BigInt(3)]]);
    assert_eq!(other.execute_one(sql).unwrap().rows, [vec![BigInt(2)]]);
    other.execute_one("create or replace view integers as select * from generate_series(9,-10000000,-2) tbl(i)").unwrap();
    assert_eq!(db.execute_one(sql).unwrap().rows, page.rows);
    db.execute_one("commit").unwrap();
    let page = db
        .execute_one("select * from integers t(x) limit 2 offset 2")
        .unwrap();
    assert_eq!(page.names, ["x"]);
    assert_eq!(page.rows, [vec![BigInt(5)], vec![BigInt(3)]]);
    assert_eq!(
        db.execute_one("with integers(i) as (values (42)) select * from integers limit 1")
            .unwrap()
            .rows,
        [vec![Int(42)]]
    );
}

#[test]
fn scalar_inputs_use_the_views_with_scope() {
    let mut db = Session::default();
    db.execute_one("create view v as with t(i) as (values (5)) select (select i from t) as x")
        .unwrap();
    let result = db
        .execute_one("with t(i) as (values (9)) select x from v")
        .unwrap();
    assert_eq!(result.rows, [vec![Int(5)]]);
}

#[test]
fn range_view_pages_accept_narrow_integer_bounds() {
    use pointer::Value::BigInt;
    let mut db = Session::default();
    db.execute_one(
        "create view v as select * from range(1::tinyint, 100::smallint, 2::tinyint) t(i)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from v limit 2 offset 3")
            .unwrap()
            .rows,
        [vec![BigInt(7)], vec![BigInt(9)]]
    );
}

#[test]
fn only_plain_bounded_reads_skip_range_materialization() {
    use pointer::Value::BigInt;
    let mut db = Session::default();
    db.execute(
        "create view integers as select * from range(10000000) tbl(i);
        create view ordered as select * from range(5) tbl(i) order by i desc;
        create view shifted as select * from range(5) tbl(i) limit 2 offset 1;
        create view bad as select * from range(0, 4, 0)",
    )
    .unwrap();
    let page = db.execute_one("select * from integers limit 5").unwrap();
    assert_eq!(page.names, ["i"]);
    assert_eq!(
        page.rows,
        (0..5).map(|i| vec![BigInt(i)]).collect::<Vec<_>>()
    );
    assert_eq!(
        db.execute_one("select * from integers limit 5 offset 9999999")
            .unwrap()
            .rows,
        [vec![BigInt(9999999)]]
    );
    assert!(
        db.execute_one("select * from integers limit 5 offset 10000000")
            .unwrap()
            .rows
            .is_empty()
    );
    assert_eq!(
        db.execute_one("select * from ordered limit 1")
            .unwrap()
            .rows,
        [vec![BigInt(4)]]
    );
    assert_eq!(
        db.execute_one("select * from shifted limit 2 offset 1")
            .unwrap()
            .rows,
        [vec![BigInt(2)]]
    );
    for sql in [
        "select * from integers",
        "select * from integers limit 1000001",
        "select * from integers a(i,j) limit 1",
        "select * from integers where missing limit 1",
        "select * from bad limit 0",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

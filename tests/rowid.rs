use pointer::{Session, Value::*};

#[test]
fn ids_survive_filter_sort_mutations_and_rename() {
    let mut db = Session::default();
    db.execute(
        "create table t as select range as i from range(4);
        delete from t where t.rowid=1;
        update t set i=rowid+10 where rowid=2;
        alter table t rename to u;
        insert into u values (7)",
    )
    .unwrap();
    let out = db
        .execute_one("select a.ROWID, * from u a where i>0 order by i")
        .unwrap();
    assert_eq!(out.names, ["rowid", "i"]);
    assert_eq!(
        out.rows,
        [
            vec![BigInt(3), BigInt(3)],
            vec![BigInt(4), BigInt(7)],
            vec![BigInt(2), BigInt(12)]
        ]
    );
    let sorted = db
        .execute_one("select * from u order by rowid desc limit 2")
        .unwrap();
    assert_eq!(sorted.names, ["i"]);
    assert_eq!(sorted.rows, [vec![BigInt(7)], vec![BigInt(3)]]);
    assert_eq!(
        db.execute_one("select sum(rowid), min(rowid) from u")
            .unwrap()
            .rows,
        [vec![HugeInt(9), BigInt(0)]]
    );
}

#[test]
fn inferred_bigint_rounds_decimal_text_without_losing_large_digits() {
    let mut db = Session::default();
    db.execute("create table t(i int); create table ids as select rowid as id from t;
                insert into ids values ('2.5'), ('-25e-1'), ('9007199254740993.5'), ('-9223372036854775807.5')").unwrap();
    assert_eq!(
        db.execute_one("select id from ids").unwrap().rows,
        [
            vec![BigInt(3)],
            vec![BigInt(-3)],
            vec![BigInt(9007199254740994)],
            vec![BigInt(i64::MIN)]
        ]
    );
}

#[test]
fn inferred_bigint_columns_preserve_integer_text_exactly() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); create table ids as select rowid as id from t;
                insert into ids values ('9007199254740993'), ('9223372036854775807')",
    )
    .unwrap();
    assert!(
        db.execute_one("insert into ids values ('-9223372036854775809')")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select id from ids order by id")
            .unwrap()
            .rows,
        [vec![BigInt(9007199254740993)], vec![BigInt(i64::MAX)]]
    );
}

#[test]
fn rowid_expressions_keep_signed_64_bit_precision() {
    let mut db = Session::default();
    db.execute("create table t as select range as i from range(2)")
        .unwrap();
    let out = db
        .execute_one(
            "select rowid + 2147483647, 2147483647 * (rowid + 2147483647)
         from t where rowid = 1",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![BigInt(2147483648), BigInt(2147483647 * 2147483648)]]
    );
}

#[test]
fn only_base_tables_supply_a_read_only_hidden_column() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (7)")
        .unwrap();
    for sql in [
        "update t set rowid=1",
        "insert into t(rowid) values (3)",
        "select rowid from range(2)",
        "select rowid from (select * from t) s",
        "select rowid from t a, t b",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    db.execute(
        "alter table t add rowid int; update t set rowid=99;
        insert into t(rowid,i) values (42,8)",
    )
    .unwrap();
    let out = db.execute_one("select * from t order by rowid").unwrap();
    assert_eq!(out.names, ["i", "rowid"]);
    assert_eq!(out.rows, [vec![Int(8), Int(42)], vec![Int(7), Int(99)]]);
    db.execute_one("alter table t drop rowid").unwrap();
    assert_eq!(
        db.execute_one("select rowid from t").unwrap().rows,
        [vec![BigInt(0)], vec![BigInt(1)]]
    );
}

#[test]
fn outer_join_pads_hidden_slots_without_expanding_them() {
    let mut db = Session::default();
    db.execute("create table t as select range as i from range(2)")
        .unwrap();
    let out = db
        .execute_one(
            "select *, a.rowid, b.rowid from t a
         left join t b on a.rowid=b.rowid+1 order by a.rowid",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![BigInt(0), Null, BigInt(0), Null],
            vec![BigInt(1), BigInt(0), BigInt(1), BigInt(0)]
        ]
    );
}

#[test]
fn snapshots_keep_old_ids_and_merge_disjoint_appends() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (10),(20)")
        .unwrap();
    let mut old = db.connect();
    old.execute_one("begin").unwrap();
    db.execute("delete from t where rowid=0; insert into t values (30)")
        .unwrap();
    old.execute("update t set i=21 where rowid=1; insert into t values (40)")
        .unwrap();
    let sql = "select rowid, i from t order by rowid";
    assert_eq!(
        old.execute_one(sql).unwrap().rows,
        [
            vec![BigInt(0), Int(10)],
            vec![BigInt(1), Int(21)],
            vec![BigInt(36_028_797_018_960_000), Int(40)]
        ]
    );
    assert_eq!(
        db.execute_one(sql).unwrap().rows,
        [vec![BigInt(1), Int(20)], vec![BigInt(2), Int(30)]]
    );
    old.execute_one("commit").unwrap();
    assert_eq!(
        db.execute_one(sql).unwrap().rows,
        [
            vec![BigInt(1), Int(21)],
            vec![BigInt(2), Int(30)],
            vec![BigInt(3), Int(40)]
        ]
    );
}

#[test]
fn concurrent_update_publishes_only_surviving_private_rows() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (0)")
        .unwrap();
    let mut other = db.connect();
    db.execute("begin; insert into t values (1),(2); delete from t where rowid=36028797018960000")
        .unwrap();
    other.execute_one("update t set i=10 where i=0").unwrap();
    db.execute("commit; insert into t values (3)").unwrap();
    assert_eq!(
        db.execute_one("select rowid from t order by rowid")
            .unwrap()
            .rows,
        [vec![BigInt(0)], vec![BigInt(1)], vec![BigInt(2)]]
    );
}

#[test]
fn bare_name_prefers_declared_column_over_another_tables_hidden_id() {
    let mut db = Session::default();
    db.execute(
        "create table a(i int); insert into a values (42);
                create table b(rowid int); insert into b values (42)",
    )
    .unwrap();
    let out = db
        .execute_one("select rowid, a.rowid from a join b on a.i=rowid")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(42), BigInt(0)]]);
    assert!(db.execute_one("select rowid from b x, b y").is_err());
}

#[test]
fn update_from_and_window_use_ids_before_projection() {
    let mut db = Session::default();
    db.execute(
        "create table t as select range as i from range(4);
        delete from t where rowid = 1;
        update t as a set i = b.rowid + 10 from t as b where a.rowid = b.rowid + 1",
    )
    .unwrap();
    let out = db
        .execute_one("select t.* from t qualify row_number() over(order by rowid desc)=1")
        .unwrap();
    assert_eq!(out.names, ["i"]);
    assert_eq!(out.rows, [vec![BigInt(12)]]);
    let out = db
        .execute_one("select distinct i > 0 as x from t order by rowid desc")
        .unwrap();
    assert_eq!(out.names, ["x"]);
    assert_eq!(out.rows, [vec![Bool(true)], vec![Bool(false)]]);
}

#[test]
fn pending_append_uses_next_id_after_deletion() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int); insert into t values (1),(2);
        delete from t where rowid=0;
        begin; insert into t values (3);
        update t set i=case when rowid=36028797018960000 then 42 else i end where rowid=36028797018960000;
        commit",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select rowid,i from t order by rowid")
            .unwrap()
            .rows,
        [vec![BigInt(1), Int(2)], vec![BigInt(2), Int(42)]]
    );
}

#[test]
fn restart_preserves_gaps_and_allocation_after_a_trailing_delete() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(i int); insert into t values(1),(2),(3);
        delete from t where rowid=0 or rowid=2",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    db.execute_one("insert into t values (4)").unwrap();
    assert_eq!(
        db.execute_one("select rowid,i from t order by rowid")
            .unwrap()
            .rows,
        [vec![BigInt(1), Int(2)], vec![BigInt(3), Int(4)]]
    );
}

#[test]
fn using_keeps_the_declared_rowid_at_its_star_position() {
    let mut db = Session::default();
    db.execute(
        "create table a(i int); insert into a values(3),(2);
        create table b(j int,rowid int);insert into b values(7,0)",
    )
    .unwrap();
    let out = db
        .execute_one("select * from a right join b using(rowid)")
        .unwrap();
    assert_eq!(out.names, ["i", "j", "rowid"]);
    assert_eq!(out.rows, [vec![Int(3), Int(7), Int(0)]]);
    let out = db
        .execute_one("select *,b.rowid from a left join b using(rowid) order by i")
        .unwrap();
    assert_eq!(out.rows[0], [Int(2), Null, BigInt(1), Null]);
}

#[test]
fn delete_returning_can_read_the_old_id_but_updates_cannot() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values(1),(2); delete from t where rowid=0")
        .unwrap();
    assert!(
        db.execute_one("update t set i=4 where rowid=1 returning rowid")
            .is_err()
    );
    let out = db.execute_one("delete from t returning rowid,*").unwrap();
    assert_eq!(out.names, ["rowid", "i"]);
    assert_eq!(out.rows, [vec![BigInt(1), Int(2)]]);
}

#[test]
fn ranking_alias_wins_over_hidden_sort_key_case_insensitively() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values(2),(1)")
        .unwrap();
    let out = db
        .execute_one("select i,row_number() over(order by i) as ROWID from t order by rowid")
        .unwrap();
    assert_eq!(out.rows[0][0], Int(1));
}

#[test]
fn union_sort_keeps_exact_alias_when_another_branch_has_an_uppercase_alias() {
    let mut db = Session::default();
    let out = db.execute_one("select 2 as rowid,3 as b union all select 1 as x,row_number() over() as ROWID order by rowid").unwrap();
    assert_eq!(out.rows[0][0], Int(1));
}

#[test]
fn membership_and_ordered_aggregate_bind_hidden_inputs() {
    let mut db = Session::default();
    db.execute("create table t(i int); insert into t values (7),(8),(9)")
        .unwrap();
    assert_eq!(
        db.execute_one("select i from t where rowid in (1,3)")
            .unwrap()
            .rows,
        [vec![Int(8)]]
    );
    assert_eq!(
        db.execute_one("select first(i order by rowid desc) from t")
            .unwrap()
            .rows,
        [vec![Int(9)]]
    );
}

#[test]
fn only_successful_indexed_assignments_replace_rows() {
    let mut db = Session::default();
    db.execute(
        "create table t(k int primary key, u int unique, v int not null);
                insert into t values (1,10,100),(2,20,200);
                update t set v=101 where k=1",
    )
    .unwrap();
    let sql = "select rowid,k from t order by k";
    let before = db.execute_one(sql).unwrap().rows;
    assert_eq!(before, [vec![BigInt(0), Int(1)], vec![BigInt(1), Int(2)]]);
    for failed in [
        "update t set k=2 where k=1",
        "update t set u=20 where k=1",
        "update t set k=3 where k=1 returning cast('oops' as int)",
    ] {
        assert!(db.execute_one(failed).is_err());
        assert_eq!(db.execute_one(sql).unwrap().rows, before);
    }
    db.execute_one("update t set k=k where k=1").unwrap();
    assert_eq!(db.execute_one(sql).unwrap().rows[0][0], BigInt(2));
    db.execute_one("update t set u=21 where k=2").unwrap();
    assert_eq!(db.execute_one(sql).unwrap().rows[1][0], BigInt(3));
    db.execute_one("update t set k=3 where k=1").unwrap();
    assert_eq!(db.execute_one(sql).unwrap().rows[1][0], BigInt(4));
}

#[test]
fn key_rewrites_are_private_until_commit_and_rollback_consumes_no_ids() {
    let mut db = Session::default();
    db.execute("create table t(k int primary key); insert into t values (1),(2)")
        .unwrap();
    let mut other = db.connect();
    let sql = "select rowid,k from t order by k";
    db.execute("begin; update t set k=3 where k=1").unwrap();
    assert_eq!(
        db.execute_one(sql).unwrap().rows[1],
        [BigInt(36_028_797_018_960_000), Int(3)]
    );
    assert_eq!(other.execute_one(sql).unwrap().rows[0], [BigInt(0), Int(1)]);
    db.execute("rollback; begin; update t set k=3 where k=1; update t set k=4 where k=3")
        .unwrap();
    assert_eq!(
        db.execute_one(sql).unwrap().rows[1],
        [BigInt(36_028_797_018_960_001), Int(4)]
    );
    db.execute_one("commit").unwrap();
    assert_eq!(
        other.execute_one(sql).unwrap().rows,
        [vec![BigInt(1), Int(2)], vec![BigInt(2), Int(4)]]
    );
}

#[test]
fn indexed_upserts_replace_in_input_order_before_new_inserts() {
    let mut db = Session::default();
    db.execute("create table t(k int primary key,v int);insert into t values(1,1),(2,2);
        insert into t values (3,9),(2,4),(1,5) on conflict(k) do update set k=excluded.k, v=excluded.v;
        insert into t values(1,42) on conflict(k) do update set v=excluded.v").unwrap();
    assert_eq!(
        db.execute_one("select rowid,* from t order by rowid")
            .unwrap()
            .rows,
        [
            vec![BigInt(2), Int(2), Int(4)],
            vec![BigInt(3), Int(1), Int(42)],
            vec![BigInt(4), Int(3), Int(9)]
        ]
    );
}

#[test]
fn scalar_and_membership_sources_bind_their_own_row_ids() {
    let mut db = Session::default();
    db.execute("create table t(k tinyint primary key,v smallint); insert into t values(1,3),(2,2)")
        .unwrap();
    assert_eq!(db.execute_one("select rowid,k+(select 1),v from t where rowid in (select rowid from t) order by t.rowid desc").unwrap().rows,
        [vec![BigInt(1), Int(3), SmallInt(2)],vec![BigInt(0), Int(2), SmallInt(3)]]);
    assert_eq!(
        db.execute_one(
            "select (select max(rowid) from t),exists(select k from t order by rowid limit 1)"
        )
        .unwrap()
        .rows,
        [vec![BigInt(1), Bool(true)]]
    );
}

#[test]
fn rowid_sort_does_not_force_unused_derived_scalars() {
    let mut db = Session::default();
    let source = "(select (select 'bad'::int) i,1 as rowid order by rowid) t";
    assert!(
        db.execute_one(
            "select (select 'bad'::int) from (select 1 as rowid order by rowid) t where rowid=2"
        )
        .unwrap()
        .rows
        .is_empty()
    );
    assert_eq!(
        db.execute_one(&format!(
            "select row_number() over(order by i) r from {source} qualify r=1"
        ))
        .unwrap()
        .rows,
        [vec![Int(1)]]
    );
    db.execute("create table t(k int);insert into t values(1)")
        .unwrap();
    assert!(
        db.execute_one(
            "select (select 'bad'::int) from (select 1 as x from t order by rowid) u where x=2"
        )
        .unwrap()
        .rows
        .is_empty()
    );
}

#[test]
fn exists_rowid_alias_does_not_require_unrelated_scalar_after_star() {
    let mut db = Session::default();
    assert_eq!(db.execute_one("select exists(select *, 1 as rowid,(select 1 union all select 2) from range(1) order by rowid limit 1)").unwrap().rows,[vec![Bool(true)]]);
    assert!(db.execute_one("select exists(select *, (select 1 union all select 2) as rowid from range(1) order by rowid limit 1)").is_err());
}

#[test]
fn compact_tail_ids_follow_the_base_across_restart_and_edit() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table s as select i from range(3) r(i);
        create table t as select i,concat('a',i) as v from range(1) r(i);
        insert into t select i,concat('n',i) from s",
    )
    .unwrap();
    let sql = "select rowid,v from t order by rowid";
    let expected = [
        vec![BigInt(0), Text("a0".into())],
        vec![BigInt(1), Text("n0".into())],
        vec![BigInt(2), Text("n1".into())],
        vec![BigInt(3), Text("n2".into())],
    ];
    assert_eq!(db.execute_one(sql).unwrap().rows, expected);
    db = db.restart().unwrap();
    assert_eq!(db.execute_one(sql).unwrap().rows, expected);
    db.execute("delete from t where rowid=2; insert into t values(4,'new')")
        .unwrap();
    assert_eq!(
        db.execute_one("select rowid from t order by rowid")
            .unwrap()
            .rows,
        [
            vec![BigInt(0)],
            vec![BigInt(1)],
            vec![BigInt(3)],
            vec![BigInt(4)]
        ]
    );
}

use pointer::{Session, Value};

fn rows(db: &mut Session) -> Vec<Vec<Value>> {
    db.execute_one("select * from t").unwrap().rows
}

#[test]
fn snapshots_include_catalog_and_are_refreshed_only_after_transaction_end() {
    let mut a = Session::default();
    a.execute(
        "create table t(i int); insert into t values (1); begin transaction;
               alter table t add j int default 3; insert into t(i) values (2)",
    )
    .unwrap();
    let mut b = a.connect();
    b.execute_one("begin").unwrap();
    assert_eq!(rows(&mut b), [vec![Value::Int(1)]]);
    a.execute_one("commit transaction").unwrap();
    assert_eq!(rows(&mut b), [vec![Value::Int(1)]]);
    b.execute_one("commit").unwrap();
    assert_eq!(
        rows(&mut b),
        [
            vec![Value::Int(1), Value::Int(3)],
            vec![Value::Int(2), Value::Int(3)]
        ]
    );
    b.execute("begin; alter table t rename to u; create table t(k int); rollback transaction")
        .unwrap();
    assert_eq!(rows(&mut b), rows(&mut a));
    assert!(b.execute_one("select * from u").is_err());
    assert!(Session::default().execute_one("select * from t").is_err());
}

#[test]
fn concurrent_changes_follow_row_identity_and_rebase_private_appends() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create table t as select range as i from range(3); begin")
        .unwrap();
    b.execute("begin; delete from t where i=0; insert into t values (4)")
        .unwrap();
    a.execute("update t set i=10 where i=1; insert into t values (5); commit")
        .unwrap();
    assert_eq!(
        rows(&mut b),
        [
            vec![Value::BigInt(1)],
            vec![Value::BigInt(2)],
            vec![Value::BigInt(4)]
        ]
    );
    b.execute_one("commit").unwrap();
    assert_eq!(rows(&mut a), [10, 2, 5, 4].map(|i| vec![Value::BigInt(i)]));
    a.execute("begin; delete from t where i=5").unwrap();
    b.execute("update t set i=9 where i=4").unwrap();
    a.execute_one("commit").unwrap();
    assert_eq!(rows(&mut b), [10, 2, 9].map(|i| vec![Value::BigInt(i)]));
}

#[test]
fn conflicts_never_publish_part_of_a_transaction() {
    for other in [
        "update t set i=1",
        "delete from t",
        "alter table t add x int",
        "drop table t",
        "drop table t; create table t(i int); insert into t values (1)",
    ] {
        let mut a = Session::default();
        let mut b = a.connect();
        a.execute(
            "create table t(i int); insert into t values (1);
                   create table guard(i int); begin; insert into guard values (3);
                   update t set i=2",
        )
        .unwrap();
        b.execute(other).unwrap();
        assert!(
            a.execute_one("commit").unwrap_err().contains("conflict"),
            "{other}"
        );
        assert!(
            b.execute_one("select * from guard")
                .unwrap()
                .rows
                .is_empty()
        );
        assert!(a.execute_one("rollback").is_err());
    }
}

#[test]
fn rollback_disconnect_and_aborted_commit_discard_only_private_changes() {
    let mut a = Session::default();
    a.execute("create table t(i int)").unwrap();
    for failure in ["begin", "select 'bad'::int", "invalid sql"] {
        let mut b = a.connect();
        b.execute("begin; insert into t values (42)").unwrap();
        assert!(b.execute_one(failure).is_err());
        assert!(b.execute_one("select 1").unwrap_err().contains("aborted"));
        b.execute_one("commit").unwrap();
        assert!(rows(&mut a).is_empty());
    }
    a.connect()
        .execute("begin; insert into t values (42)")
        .unwrap();
    assert!(rows(&mut a).is_empty());
    assert!(a.execute_one("commit").is_err());
    assert!(a.execute_one("begin; commit").is_err());
    assert!(a.execute_one("rollback").is_err());
}

#[test]
fn no_op_writes_do_not_conflict_with_schema_changes() {
    for local_no_op in [false, true] {
        let mut a = Session::default();
        let mut b = a.connect();
        a.execute("create table t(i int); begin; create table marker(i int)")
            .unwrap();
        let noop = "delete from t where i=0; update t set i=2; insert into t select * from t";
        if local_no_op {
            a.execute(noop).unwrap();
            b.execute_one("drop table t").unwrap();
        } else {
            a.execute_one("drop table t").unwrap();
            b.execute(noop).unwrap();
        }
        a.execute_one("commit").unwrap();
        b.execute_one("select * from marker").unwrap();
        assert!(b.execute_one("select * from t").is_err());
    }
}

#[test]
fn pending_storage_alters_block_other_inserts_but_not_reads_or_owner_writes() {
    for alter in [
        "add k int",
        "drop j",
        "alter j type bigint",
        "add primary key(i)",
    ] {
        let mut a = Session::default();
        let mut b = a.connect();
        a.execute(
            "create table t(i int, j int); create table u(i int);
             begin; insert into t values (1,2)",
        )
        .unwrap();
        a.execute_one(&format!("alter table t {alter}")).unwrap();
        assert!(rows(&mut b).is_empty());
        assert!(
            b.execute_one("alter table t add x int")
                .unwrap_err()
                .contains("conflict")
        );
        b.execute_one("insert into u values(1)").unwrap();
        for insert in ["insert into t values(2,null)", "insert into t values(2,3)"] {
            assert!(
                b.execute_one(insert).unwrap_err().contains("conflict"),
                "{alter}"
            );
        }
        b.execute_one("begin").unwrap();
        assert!(b.execute_one("insert into t values(3,4)").is_err());
        b.execute_one("rollback").unwrap();
        a.execute("insert into t(i) values(2); commit").unwrap();
        assert_eq!(rows(&mut b).len(), 2);
        b.execute_one("insert into t(i) values(3)").unwrap();
    }
}

#[test]
fn committed_storage_alters_reject_inserts_through_pinned_snapshots() {
    for alter in [
        "add k int",
        "drop j",
        "alter j type bigint",
        "add primary key(i)",
    ] {
        for explicit in [false, true] {
            let mut a = Session::default();
            let mut b = a.connect();
            a.execute("create table t(i int, j int); insert into t values(1,2)")
                .unwrap();
            b.execute_one("begin").unwrap();
            let before = rows(&mut b);
            if explicit {
                a.execute_one("begin").unwrap();
            }
            a.execute_one(&format!("alter table t {alter}")).unwrap();
            if explicit {
                a.execute_one("commit").unwrap();
            }
            assert_eq!(rows(&mut b), before);
            assert!(
                b.execute_one("insert into t values(2,3)")
                    .unwrap_err()
                    .contains("conflict"),
                "{alter}"
            );
            b.execute_one("rollback").unwrap();
            b.execute_one("insert into t(i) values(2)").unwrap();
        }
    }
}

#[test]
fn staged_drop_then_rename_retires_the_original_storage() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create table t(i int, j int); insert into t values(0,0)")
        .unwrap();
    b.execute("begin; select * from t").unwrap();
    a.execute(
        "begin; insert into t values(1,2); alter table t drop j;
               alter table t rename to u; commit",
    )
    .unwrap();
    assert!(
        b.execute_one("insert into t values(2,3)")
            .unwrap_err()
            .contains("conflict")
    );
    b.execute_one("rollback").unwrap();
    b.execute_one("insert into u values(2)").unwrap();
}

#[test]
fn metadata_commit_leaves_pinned_inserts_private_until_commit() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute_one("create table t(i int)").unwrap();
    b.execute("begin; select * from t").unwrap();
    a.execute("begin; alter table t rename i to j; commit")
        .unwrap();
    b.execute_one("insert into t values(1)").unwrap();
    assert!(b.execute_one("commit").unwrap_err().contains("conflict"));
    assert!(rows(&mut a).is_empty());
}

#[test]
fn earlier_appends_cannot_publish_during_alter() {
    for flush in [false, true] {
        let mut a = Session::default();
        let mut b = a.connect();
        a.execute("create table t(i int); create table u(i int)")
            .unwrap();
        b.execute("begin; insert into u values(1); insert into t values(1)")
            .unwrap();
        if flush {
            assert_eq!(rows(&mut b).len(), 1);
        }
        a.execute("begin; alter table t add j int").unwrap();
        assert!(b.execute_one("commit").unwrap_err().contains("conflict"));
        a.execute_one("commit").unwrap();
        assert!(rows(&mut b).is_empty());
        assert!(b.execute_one("select * from u").unwrap().rows.is_empty());
    }
}

#[test]
fn deleted_private_appends_do_not_block_either_commit() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create table t(i int); create table u(i int); insert into t values(1)")
        .unwrap();
    b.execute("begin; insert into u values(1); insert into t values(2); delete from t where i=2")
        .unwrap();
    a.execute("begin; alter table t add j int").unwrap();
    b.execute_one("commit").unwrap();
    a.execute_one("commit").unwrap();
    assert_eq!(rows(&mut a), [vec![Value::Int(1), Value::Null]]);
    assert_eq!(a.execute_one("select * from u").unwrap().rows.len(), 1);
}

#[test]
fn alter_reservations_end_with_the_transaction() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    for end in ["rollback", "abort", "disconnect", "failed commit"] {
        let mut a = db.connect();
        a.execute("begin; alter table t add j int").unwrap();
        match end {
            "rollback" => {
                a.execute_one("rollback").unwrap();
            }
            "abort" => {
                assert!(a.execute_one("select * from missing").is_err());
                a.execute_one("commit").unwrap();
            }
            "disconnect" => drop(a),
            _ => {
                a.execute_one("create table u(i int)").unwrap();
                db.execute_one("create table u(i int)").unwrap();
                assert!(a.execute_one("commit").is_err());
            }
        }
        db.execute_one("insert into t values(1)").unwrap();
    }
}

#[test]
fn metadata_alter_conflicts_at_commit_not_at_explicit_insert() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create table t(i int); begin; alter table t rename i to j")
        .unwrap();
    b.execute_one("insert into t select * from t").unwrap();
    b.execute("begin; insert into t values(1)").unwrap();
    assert!(b.execute_one("commit").unwrap_err().contains("conflict"));
    a.execute_one("rollback").unwrap();
    assert!(rows(&mut b).is_empty());
}

#[test]
fn failed_or_rolled_back_alter_does_not_block_appends() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("create table t(i int); begin").unwrap();
    assert!(a.execute_one("alter table t drop missing").is_err());
    b.execute_one("insert into t values(1)").unwrap();
    a.execute_one("rollback").unwrap();
    b.execute("begin; insert into t values(2)").unwrap();
    a.execute("begin; alter table t add j int; rollback")
        .unwrap();
    b.execute_one("commit").unwrap();
    assert_eq!(rows(&mut a).len(), 2);
}

#[test]
fn deleted_row_identity_is_not_reused_across_overlapping_snapshots() {
    let mut a = Session::default();
    let mut b = a.connect();
    let mut c = a.connect();
    a.execute("create table t(i int); begin; insert into t values (10)")
        .unwrap();
    b.execute_one("insert into t values (20)").unwrap();
    c.execute("begin; update t set i=30").unwrap();
    b.execute_one("delete from t").unwrap();
    a.execute_one("commit").unwrap();
    assert!(c.execute_one("commit").is_err());
    assert_eq!(rows(&mut b), [vec![Value::Int(10)]]);
}

#[test]
fn stale_insert_conflicts_depend_on_whether_the_target_is_opened() {
    for (threads, query, conflict) in [
        (2, "select 1 where false", true),
        (2, "select 1 from range(0)", false),
        (2, "select 1 from generate_series(2,1)", false),
        (2, "select 1 from range(0) order by 1", true),
        (2, "select 1 from range(0) limit 0", true),
        (2, "select 1 from range(1) limit (1-1)", true),
        (2, "select 1 from range(1) limit (random()*0)", false),
        (2, "select 1 from range(1) limit (select 0)", false),
        (2, "select 1 from range(0) limit (1+1)", false),
        (
            2,
            "select row_number() over(order by range) from range(0)",
            true,
        ),
        (2, "select row_number() over() from range(0)", false),
        (
            2,
            "select row_number() over(partition by range order by range) from range(0)",
            false,
        ),
        (
            2,
            "select 1 from range(0) qualify row_number() over(order by range)>0",
            true,
        ),
        (
            2,
            "select 1 from range(0) qualify row_number() over()>0",
            false,
        ),
        (
            2,
            "select distinct row_number() over(order by range) from range(0)",
            false,
        ),
        (
            2,
            "select distinct row_number() over(order by range) from range(0) order by 1",
            true,
        ),
        (2, "select distinct 1 from range(1) where false", false),
        (2, "select distinct i from t", false),
        (2, "select distinct i from t order by 1", true),
        (2, "select distinct 1 from range(1) limit 0", true),
        (2, "select 1 from range(1) where false", true),
        (2, "select 1 from range(1) where range > 4", false),
        (2, "select 1 where false returning *", false),
        (1, "select 1 where false", false),
        (1, "select 1", true),
    ] {
        check_stale_insert(threads, "", query, conflict);
    }
}

fn check_stale_insert(threads: usize, setup: &str, query: &str, conflict: bool) {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute(&format!(
        "set threads={threads}; create table t(i int); create table u(i int); {setup}"
    ))
    .unwrap();
    b.execute("begin; select * from t; insert into u values(1)")
        .unwrap();
    a.execute("begin; alter table t add j int; commit").unwrap();
    let result = b.execute_one(&format!("insert into t {query}"));
    b.execute_one("commit").unwrap();
    let writes = a.execute_one("select * from u").unwrap().rows;
    assert_eq!(
        writes.len(),
        usize::from(!conflict),
        "{setup}; {query}: {result:?}"
    );
    if conflict {
        assert!(result.unwrap_err().contains("conflict"));
    } else {
        result.unwrap();
    }
    assert!(rows(&mut a).is_empty());
}

#[test]
fn stale_distinct_insert_opens_target_when_the_projection_is_a_key() {
    for (schema, column, predicate, conflict) in [
        ("i int primary key", "i", "i is null", true),
        ("i int unique not null", "i", "i is null", true),
        ("i int unique", "i", "i is null", false),
        ("i int not null", "i", "i is null", false),
        ("i int, j int, primary key(i,j)", "i", "i is null", false),
        ("i int primary key", "i + 1", "i is null", false),
        ("i int primary key", "i", "false", false),
        ("i int primary key", "i", "false and i > 0", false),
        ("i int primary key", "i", "i > 0 and false", false),
        ("i int primary key", "i", "false or i > 0", true),
    ] {
        let query = format!("select distinct {column} from s where {predicate}");
        check_stale_insert(2, &format!("create table s({schema})"), &query, conflict);
    }
}

#[test]
fn distinct_key_requires_an_order_preserving_plan() {
    for (extra_column, query, conflict) in [
        (true, "i, count(*) from s where i is null group by i", false),
        (false, "i from s where i is null group by i", true),
        (
            true,
            "i, row_number() over(partition by i) from s where i is null",
            false,
        ),
        (
            false,
            "i from s where i is null qualify row_number() over(partition by i)>0",
            false,
        ),
        (
            false,
            "i from s where i is null qualify row_number() over(order by i)>0",
            true,
        ),
    ] {
        let setup = if extra_column {
            "create table s(i int primary key); alter table t add n bigint"
        } else {
            "create table s(i int primary key)"
        };
        check_stale_insert(2, setup, &format!("select distinct {query}"), conflict);
    }
}

#[test]
fn adding_a_primary_key_only_enables_distinct_elimination_after_commit() {
    let mut a = Session::default();
    let mut b = a.connect();
    a.execute("set threads=2; create table t(i int); create table u(i int); create table s(i int)")
        .unwrap();
    for (alter, conflict) in [
        ("alter table t add j int", false),
        ("alter table t drop j", true),
    ] {
        b.execute("begin; select * from t; insert into u values(1)")
            .unwrap();
        if !conflict {
            b.execute_one("alter table s add primary key(i)").unwrap();
        }
        a.execute_one(alter).unwrap();
        let result = b.execute_one("insert into t(i) select distinct i from s where i is null");
        b.execute_one("commit").unwrap();
        assert_eq!(
            a.execute_one("select * from u").unwrap().rows,
            [vec![Value::Int(1)]]
        );
        if conflict {
            assert!(result.unwrap_err().contains("conflict"));
        } else {
            result.unwrap();
        }
    }
    assert!(a.execute_one("insert into s values(null)").is_err());
}

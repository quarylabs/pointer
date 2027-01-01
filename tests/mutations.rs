use pointer::{Session, Value::*};

#[test]
fn drop_table_cascade_respects_existence_and_rollback() {
    let mut db = Session::default();
    db.execute("create table t(i int primary key); insert into t values (1)")
        .unwrap();
    for sql in [
        "drop table t cascade cascade",
        "drop table t \"cascade\"",
        "create table child(i int references t(missing))",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    db.execute_one("create table child(i int references t(i))")
        .unwrap();
    assert!(db.execute_one("drop table t cascade").is_err());
    db.execute_one("drop table child").unwrap();
    db.execute("begin; drop table if exists T CaScAdE").unwrap();
    assert!(db.execute_one("select * from t").is_err());
    db.execute_one("rollback").unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(1)]]
    );
    db.execute("drop table t cascade; drop table if exists t cascade")
        .unwrap();
    assert!(db.execute_one("drop table t cascade").is_err());
}

#[test]
fn prepared_delete_rebinds_after_drop_table_cascade() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int);
         prepare d as delete from t where i = $1;
         drop table t cascade",
    )
    .unwrap();
    assert!(db.execute_one("execute d(1)").is_err());
    db.execute_one("create table t(j int)").unwrap();
    assert!(db.execute_one("execute d(1)").is_err());
    db.execute(
        "drop table t cascade;
         create table t(j int, i int);
         insert into t values (1, 2), (2, 1);
         execute d(1)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(1), Int(2)]]
    );
}

#[test]
fn type_changes_recast_original_defaults_not_backfilled_values() {
    let mut db = Session::default();
    db.execute(
        "create table t(k int); insert into t values (1);
        alter table t add v int default 1.25;
        alter table t alter v type double;
        insert into t(k) values (2)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select v from t order by v").unwrap().rows,
        [vec![Real(1.0)], vec![Real(1.25)]]
    );
}

#[test]
fn defaults_follow_columns_and_only_apply_to_omitted_values() {
    let mut db = Session::default();
    db.execute(
        "create table t(a int default 5, b int, c varchar default 'c');
        insert into t(b) values (1);
        alter table t add column flag boolean default true;
        alter table t drop column a;
        alter table t rename column b to id;
        alter table t rename to items;
        alter table items add column if not exists flag boolean default false;
        insert into items(flag,id) values (null,2);
        alter table items alter column c set default 'new';
        insert into items(id) values (3);
        alter table items alter c drop default;
        insert into items(id) values (4)",
    )
    .unwrap();
    let out = db.execute_one("select * from items order by id").unwrap();
    assert_eq!(out.names, ["id", "c", "flag"]);
    assert_eq!(
        out.rows,
        [
            vec![Int(1), Text("c".into()), Bool(true)],
            vec![Int(2), Text("c".into()), Null],
            vec![Int(3), Text("new".into()), Bool(true)],
            vec![Int(4), Null, Bool(true)]
        ]
    );
    assert!(db.execute_one("select * from t").is_err());
    db.execute("drop table items; drop table if exists items")
        .unwrap();
    assert!(db.execute_one("drop table items").is_err());
}

#[test]
fn invalid_changes_leave_schema_defaults_and_rows_intact() {
    let mut db = Session::default();
    db.execute(
        "create table t(i int default 2, s varchar);
        insert into t(s) values ('3'), ('bad'); create table u(k int)",
    )
    .unwrap();
    for sql in [
        "alter table t rename to u",
        "alter table t rename column s to i",
        "alter table t add i int",
        "alter table t add x int default i",
        "alter table t alter i set default 'bad'",
        "alter table t alter s type int",
        "alter table u drop k",
        "insert into t(i,i) values (6,7)",
        "insert into t(i) values ('1'), ('bad')",
        "update t set i = s",
        "update t set i=3, i=4",
        "delete from t where s::int > 1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    db.execute("insert into t(s) values ('4')").unwrap();
    let out = db.execute_one("select * from t").unwrap();
    assert_eq!(out.names, ["i", "s"]);
    assert_eq!(
        out.rows,
        ["3", "bad", "4"].map(|s| vec![Int(2), Text(s.into())])
    );
}

#[test]
fn writes_read_old_rows_and_keep_column_types() {
    let mut db = Session::default();
    db.execute(
        "create table t as select i, i+10 as j from range(4) r(i);
        insert into t values (null, 42);
        update t set i=j, j=t.i where i%2=1;
        delete from t where j%2=0;
        alter table t alter column i set data type varchar using i+j",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from t order by j").unwrap().rows,
        [
            vec![Text("12".into()), BigInt(1)],
            vec![Text("16".into()), BigInt(3)]
        ]
    );
    db.execute("update t set i=7; delete from t where i='7'")
        .unwrap();
    assert_eq!(
        db.execute_one("select count(*), sum(j) from t")
            .unwrap()
            .rows,
        [vec![BigInt(0), Null]]
    );
}

#[test]
fn sum_uses_the_inferred_width_from_the_first_row() {
    let mut db = Session::default();
    let out = db
        .execute_one("select sum(v) from (values (2147483647),(1),(0.5)) t(v)")
        .unwrap();
    assert_eq!(out.rows, [vec![Real(2147483648.5)]]);
    assert_eq!(
        db.execute_one("select sum(v) from (values (2147483647),(1)) t(v)")
            .unwrap()
            .rows,
        [vec![HugeInt(2147483648)]]
    );
}

#[test]
fn sum_and_remainder_handle_nulls_and_signs() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select -5%2, 2+5%3, 1%null, null%2, 5.5%2")
            .unwrap()
            .rows,
        [vec![Int(-1), Int(4), Null, Null, Real(1.5)]]
    );
    assert_eq!(
        db.execute_one(
            "select k, sum(v), sum(v::float) from
        (values (1,2),(1,null),(1,4),(2,null)) t(k,v) group by k order by k"
        )
        .unwrap()
        .rows,
        [vec![Int(1), HugeInt(6), Real(6.)], vec![Int(2), Null, Null]]
    );
}

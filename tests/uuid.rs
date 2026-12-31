use pointer::{Session, Value::*};

#[test]
fn uuid_text_and_binary_round_trips() {
    let mut db = Session::default();
    db.execute(
        "create table t as select uuid '{-00112233--445566778899AABBCCDDEEFF-}' as u;
                create table encoded(s varchar, b blob);
                insert into encoded select u, u::blob from t",
    )
    .unwrap();
    let n = 0x00112233_4455_6677_8899_aabbccddeeff_u128;
    assert_eq!(
        db.execute_one("select s,b,s::uuid,cast(b as uuid) from encoded")
            .unwrap()
            .rows,
        [vec![
            Text("00112233-4455-6677-8899-aabbccddeeff".into()),
            Blob(Box::new(n.to_be_bytes())),
            Uuid(n),
            Uuid(n)
        ]]
    );
    assert_eq!(
        db.execute_one("select typeof(u),typeof(null::uuid),null::uuid::blob from t")
            .unwrap()
            .rows,
        [vec![Text("UUID".into()), Text("UUID".into()), Null]]
    );
}

#[test]
fn malformed_conversions_fail_without_partial_inserts() {
    let mut db = Session::default();
    db.execute("create table t(u uuid)").unwrap();
    for s in [
        "",
        "0000000000000000000000000000000",
        "000000000000000000000000000000000",
        "0000000000000000000000000000000g",
        "{00000000000000000000000000000000",
        "00000000000000000000000000000000}",
        " 00000000000000000000000000000000",
        "é",
    ] {
        assert!(db.execute_one(&format!("select uuid '{s}'")).is_err());
        assert_eq!(
            db.execute_one(&format!("select try_cast('{s}' as uuid)"))
                .unwrap()
                .rows,
            [vec![Null]]
        );
    }
    for sql in [
        "insert into t values ('00000000000000000000000000000000'),('bad')",
        "select try_cast('bad'::uuid as varchar)",
        "select 0::hugeint::uuid",
        "select uuid '00000000000000000000000000000000'::hugeint",
        "select '123456789012345'::blob::uuid",
        "select '12345678901234567'::blob::uuid",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
    assert!(db.execute_one("from t").unwrap().rows.is_empty());
}

#[test]
fn typed_keys_and_unsigned_order_survive_restart() {
    let mut db = Session::default().load_temporary().unwrap();
    db.execute(
        "create table t(u uuid unique);
        insert into t values ('FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF'), (NULL),
          ('80000000000000000000000000000000'), ('00000000000000000000000000000000'),
          ('7fffffffffffffffffffffffffffffff')",
    )
    .unwrap();
    let mut db = db.restart().unwrap();
    assert!(
        db.execute_one("insert into t values ('ffffffff-ffff-ffff-ffff-ffffffffffff')")
            .is_err()
    );
    assert_eq!(
        db.execute_one("select u from t order by u").unwrap().rows,
        [
            vec![Uuid(0)],
            vec![Uuid((1 << 127) - 1)],
            vec![Uuid(1 << 127)],
            vec![Uuid(u128::MAX)],
            vec![Null]
        ]
    );
    assert_eq!(
        db.execute_one("select min(u),max(u),count(distinct u) from t")
            .unwrap()
            .rows,
        [vec![Uuid(0), Uuid(u128::MAX), BigInt(4)]]
    );
    assert_eq!(
        db.execute_one(
            "select u from t where '7fffffffffffffffffffffffffffffff' < u
        and u <> '{FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF}'"
        )
        .unwrap()
        .rows,
        [vec![Uuid(1 << 127)]]
    );
    assert!(db.execute_one("select u from t where u = 'bad'").is_err());
}

#[test]
fn uuid_variable_default_is_reusable_sql() {
    let mut db = Session::default();
    db.execute(
        "set variable x = uuid '00112233445566778899aabbccddeeff';
        create table original(u uuid default getvariable('x'))",
    )
    .unwrap();
    let info = db.execute_one("describe original").unwrap();
    let Text(default) = &info.rows[0][4] else {
        panic!("missing default")
    };
    db.execute_one(&format!("create table copied(u uuid default {default})"))
        .unwrap();
    assert_eq!(
        db.execute_one(&format!("select {default}")).unwrap().rows,
        [vec![Uuid(0x00112233_4455_6677_8899_aabbccddeeff)]]
    );
}

#[test]
fn values_membership_adopts_uuid_for_trailing_string_literal() {
    let mut db = Session::default();
    let sql = "select uuid '00112233445566778899aabbccddeeff' in
        (values (uuid '00000000000000000000000000000000'), ('00112233445566778899AABBCCDDEEFF'))";
    assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Bool(true)]]);
    assert!(
        db.execute_one(&sql.replace("00112233445566778899AABBCCDDEEFF", "bad"))
            .is_err()
    );
}

#[test]
fn values_infer_uuid_only_for_later_string_literals() {
    let mut db = Session::default();
    db.execute_one(
        "create table uu as select x from
        (values (null::uuid), ('30313233343536373839616263646566')) t(x)",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select typeof(x), x::blob from uu order by 2")
            .unwrap()
            .rows,
        [
            vec![Text("UUID".into()), Blob(Box::new(*b"0123456789abcdef"))],
            vec![Text("UUID".into()), Null]
        ]
    );
    for sql in [
        "values ('30313233343536373839616263646566'), (null::uuid)",
        "values (null::uuid), ('30313233343536373839616263646566'::varchar)",
        "values (null::uuid), (blob '0123456789abcdef')",
        "values (blob '0123456789abcdef'), (null::uuid)",
        "values (null::uuid), ('bad')",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn uuid_union_coerces_bytes_and_text_before_projection() {
    let mut db = Session::default();
    let uuid = "uuid '30313233343536373839616263646566'";
    for other in [
        "blob '0123456789abcdef'",
        "'30313233343536373839616263646566'::varchar",
    ] {
        for (a, b) in [(uuid, other), (other, uuid)] {
            let rows = db
                .execute_one(&format!(
                    "select typeof(x), x from (select {a} as x union all select {b}) t"
                ))
                .unwrap()
                .rows;
            assert_eq!(
                rows,
                vec![
                    vec![
                        Text("UUID".into()),
                        Uuid(u128::from_be_bytes(*b"0123456789abcdef"))
                    ];
                    2
                ]
            );
        }
    }
    assert!(
        db.execute_one(&format!("select {uuid} union all select blob 'short'"))
            .is_err()
    );
}

#[test]
fn constant_null_uuid_folds_before_later_comparison_casts() {
    let mut db = Session::default();
    db.execute("create table t(u uuid, s varchar); insert into t values (null, 'bad')")
        .unwrap();
    assert_eq!(
        db.execute_one(
            "select null::uuid='bad', null::uuid=s, s=null::uuid,
            try_cast('bad' as uuid)='bad', typeof(null::uuid='bad') from t"
        )
        .unwrap()
        .rows,
        [vec![Null, Null, Null, Null, Text("BOOLEAN".into())]]
    );
    for sql in [
        "select 'bad'=null::uuid",
        "select u=s from t",
        "select null::uuid<s from t",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn uuid_equality_accepts_bytes_but_ordering_requires_explicit_casts() {
    let mut db = Session::default();
    db.execute("create table t(u uuid,b blob,s varchar);
        insert into t values ('30313233343536373839616263646566', '0123456789abcdef', '30313233343536373839616263646566')").unwrap();
    assert_eq!(
        db.execute_one(
            "select u=b, b=u, u=s, u in (b), b in (u),
        u between '00000000000000000000000000000000' and 'ffffffffffffffffffffffffffffffff',
        u::blob=b, u=b::uuid from t"
        )
        .unwrap()
        .rows,
        [vec![Bool(true); 8]]
    );
    for predicate in [
        "u<b",
        "b>=u",
        "s<u",
        "u between s and u",
        "u=blob 'short'",
        "u in (select b from t)",
    ] {
        assert!(
            db.execute_one(&format!("select {predicate} from t"))
                .is_err(),
            "{predicate}"
        );
    }
    assert_eq!(
        db.execute_one("select uuid '30313233343536373839616263646566'=blob 'short'")
            .unwrap()
            .rows,
        [vec![Bool(false)]]
    );
    db.execute("insert into t values (null, 'short', null)")
        .unwrap();
    let uuid = "uuid '30313233343536373839616263646566'";
    assert_eq!(
        db.execute_one(&format!("select b={uuid}, {uuid}=b from t order by 1"))
            .unwrap()
            .rows,
        [vec![Bool(false); 2], vec![Bool(true); 2]]
    );
    assert!(
        db.execute_one(&format!("select blob 'short'={uuid}"))
            .is_err()
    );
}

#[test]
fn constant_uuid_try_cast_skips_unused_scalar_results() {
    assert_eq!(
        Session::default()
            .execute_one(
                "select case when try_cast('bad' as uuid) is null then 1
             else (select 1 union all select 2) end"
            )
            .unwrap()
            .rows,
        [vec![Int(1)]]
    );
}

#[test]
fn try_cast_does_not_mask_invalid_blob_comparisons() {
    let mut db = Session::default();
    assert!(
        db.execute_one(r"select try_cast(('\z'::varchar=null::blob) as integer)")
            .unwrap_err()
            .contains("Invalid hex escape")
    );
    assert_eq!(
        db.execute_one(r"select try_cast((null::blob='\z'::varchar) as integer)")
            .unwrap()
            .rows,
        [vec![Null]]
    );
    assert_eq!(
        db.execute_one("select u='bad' from (values(null::uuid)) t(u)")
            .unwrap()
            .rows,
        [vec![Null]]
    );
}

#[test]
fn folded_uuid_comparisons_still_require_grouped_columns() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select (null::uuid=s)::uuid='bad' from (values ('a'), ('b')) t(s)")
            .unwrap()
            .rows,
        [vec![Null], vec![Null]]
    );
    for predicate in ["null::uuid=s", "s=null::uuid"] {
        let sql = format!("select {predicate} from (values (1,'bad')) t(i,s) group by");
        assert!(
            db.execute_one(&format!("{sql} i"))
                .unwrap_err()
                .contains("ungrouped")
        );
        assert_eq!(
            db.execute_one(&format!("{sql} s")).unwrap().rows,
            [vec![Null]]
        );
    }
}

#[test]
fn volatile_uuid_casts_are_not_evaluated_during_binding() {
    assert_eq!(Session::default().execute_one(
        "select try_cast(random()::varchar as uuid) = uuid '00000000000000000000000000000000'"
    ).unwrap().rows, [vec![Null]]);
}

use Value::{BigInt, Blob, Int, Null, Text};
use pointer::{Session, Value};

#[test]
fn null_blob_comparisons_distinguish_constants_from_scanned_rows() {
    let mut db = Session::default();
    db.execute("create table t(b blob); insert into t values (null)")
        .unwrap();
    for source in [
        "t",
        "(select b from t limit 1) u",
        "(values (null::blob), (null::blob)) v(b)",
    ] {
        for predicate in [
            r"b = '\xGG'",
            r"b < '\xGG'",
            r"'\xGG' = b",
            r"case b when '\xGG' then 1 end",
            r"case '\xGG' when b then 1 end",
            r"b between '\xGG' and 'z'",
        ] {
            let sql = format!("select {predicate} from {source}");
            assert!(
                db.execute_one(&sql)
                    .unwrap_err()
                    .contains("Invalid hex escape"),
                "{sql}"
            );
        }
        let sql = format!(r"select b = '\x61', b < '\x62' from {source}");
        assert!(
            db.execute_one(&sql)
                .unwrap()
                .rows
                .iter()
                .all(|row| row == &[Null, Null])
        );
    }
    for sql in [
        r"select null::blob = '\xGG'",
        r"select null::blob = '\xGG'::blob",
        r"select null::blob = '\z'::varchar",
        r"select b = '\xGG' from (values (null::blob)) v(b)",
        r"select b < '\xGG' from (select null::blob as b) v",
        r"select case b when '\xGG' then 1 end from (values(null::blob)) v(b)",
        r"select null::blob between '\xGG' and 'z'",
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows, [vec![Null]], "{sql}");
    }
    assert_eq!(
        db.execute_one(
            r"select b = '\xGG' from (select null::blob union all select null::blob) v(b)"
        )
        .unwrap()
        .rows,
        [vec![Null], vec![Null]]
    );
    for sql in [
        r"select '\xGG' = null::blob",
        r"select '\z'::varchar = null::blob",
        r"select b=s from (values(null::blob,'\xGG'), (blob 'a','a')) t(b,s)",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .contains("Invalid hex escape"),
            "{sql}"
        );
    }
}

#[test]
fn byte_length_sort_key_is_computed_but_not_returned() {
    let result = Session::default()
        .execute_one("select b from (values (blob 'ab'),(blob 'a')) t(b) order by octet_length(b)")
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Blob((*b"a").into())], vec![Blob((*b"ab").into())]]
    );
}

#[test]
fn folded_null_blob_operands_do_not_reserve_random_streams() {
    for expr in [
        "null::blob = random()::varchar",
        "null::blob = random()::varchar::blob",
        "case null::blob when random()::varchar then 1 end",
    ] {
        let batch = Session::default()
            .execute(&format!(
                "select setseed(0.2); select {expr}, random(); select random()"
            ))
            .unwrap();
        assert_eq!(batch[1].rows, [vec![Null, Value::Real(0.7120010743854148)]]);
        assert_eq!(batch[2].rows, [vec![Value::Real(0.7446759541052617)]]);
    }
}

#[test]
fn null_blob_comparisons_still_require_grouped_operands() {
    let mut db = Session::default();
    for expr in ["null::blob = b", "case null::blob when b::blob then 1 end"] {
        let sql = format!(r"select {expr} from (values (1,'\z')) t(i,b) group by");
        assert!(
            db.execute_one(&format!("{sql} i"))
                .unwrap_err()
                .contains("ungrouped")
        );
        assert_eq!(
            db.execute_one(&format!("{sql} b")).unwrap().rows,
            [vec![Null]]
        );
    }
}

#[test]
fn binary_comparison_casts_only_run_for_evaluated_results() {
    let mut db = Session::default();
    db.execute("create table t(b blob); insert into t values (null)")
        .unwrap();
    let rows = db
        .execute_one(
            r"select typeof(b = '\xGG'), case when false then b = '\xGG' else true end from t",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Text("BOOLEAN".into()), Value::Bool(true)]]);
    assert!(
        db.execute_one(r"select b = '\xGG' from t where false")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn simple_case_checks_binary_ordering_per_arm() {
    let mut db = Session::default();
    for sql in [
        "select case blob 'a' when < 'z'::varchar then 1 else 2 end",
        "select case 'a'::varchar when < blob 'z' then 1 else 2 end",
    ] {
        assert!(db.execute_one(sql).unwrap_err().contains("BLOB ordering"));
    }
    let rows = db
        .execute_one(
            "select case blob 'a' when < 'z' then 1 else 2 end,
                case 'a' when < blob 'z' then 1 else 2 end,
                case blob 'a' when 'a'::varchar then 1 else 2 end",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(1); 3]]);
}

#[test]
fn constant_binary_conditions_skip_dead_scalar_results() {
    let rows = Session::default()
        .execute_one(
            r"select case when blob 'a'='\x61' then 1 else (select 1 from range(2)) end,
                     case '\x61' when blob 'a' then 2 else (select 1 from range(2)) end",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(1), Int(2)]]);
}

#[test]
fn binary_session_variables_preserve_bytes_and_bind_lengths() {
    let mut db = Session::default();
    db.execute(r"set variable payload = bytea '\x80\xff'; set variable n = octet_length(getvariable('payload'))").unwrap();
    let out = db.execute_one("select distinct getvariable('payload'), getvariable('n') from range(octet_length(getvariable('payload')))").unwrap();
    assert_eq!(out.rows, [vec![Blob(vec![128, 255].into()), BigInt(2)]]);
}

#[test]
fn typeof_binds_scalar_inputs_without_requiring_one_row() {
    let mut db = Session::default();
    let rows = db
        .execute_one("select typeof((select blob 'a' from range(2)))")
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Text("BLOB".into())]]);
    for sql in [
        "select typeof((select missing from range(2)))",
        "select typeof((select 1,2))",
        "select octet_length((select blob 'a' from range(2)))",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn typeof_does_not_evaluate_a_discarded_qualify_alias() {
    let rows = Session::default()
        .execute_one(
            "select cast(v as int) as n from (values (1,'1'),(2,'bad')) t(i,v)
         qualify typeof(n) = 'INTEGER' and row_number() over (order by i) = 1",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Int(1)]]);
}

#[test]
fn byte_length_binds_returning_columns_and_qualify_aliases() {
    let mut db = Session::default();
    db.execute_one("create table t (b bytea)").unwrap();
    let inserted = db
        .execute_one(r"insert into t values (blob '\x80') returning octet_length(b)")
        .unwrap();
    assert_eq!(inserted.rows[0], [BigInt(1)]);
    let selected = db.execute_one("select b || b as payload from t qualify row_number() over () = 1 and octet_length(payload) = 2").unwrap();
    assert_eq!(selected.rows, [vec![Blob(vec![128, 128].into())]]);
}

#[test]
fn mixed_non_binary_concatenation_still_has_a_text_schema() {
    let mut db = Session::default();
    db.execute_one("create table t as select b||b as x from (select 1 union all select 'a') t(b)")
        .unwrap();
    assert_eq!(
        db.execute_one("select x, typeof(x) from t order by x")
            .unwrap()
            .rows,
        [
            vec![Text("11".into()), Text("VARCHAR".into())],
            vec![Text("aa".into()), Text("VARCHAR".into())]
        ]
    );
}

#[test]
fn later_string_literals_preserve_binary_storage() {
    let mut db = Session::default();
    db.execute_one(r"create table t as select b||b as x from (values (blob '\x80'),('a')) t(b)")
        .unwrap();
    assert_eq!(
        db.connect()
            .execute_one("select typeof(x), x from t order by x")
            .unwrap()
            .rows,
        [
            vec![Text("BLOB".into()), Blob(vec![97, 97].into())],
            vec![Text("BLOB".into()), Blob(vec![128, 128].into())],
        ]
    );
}

#[test]
fn blob_values_bind_before_evaluating_literals() {
    let mut db = Session::default();
    for sql in [
        "values ('a'), (blob 'b') limit 0",
        "values (blob 'b'), ('a'::varchar) limit 0",
        "values (blob 'b'), ('a'||'b') limit 0",
        "values (blob 'b'), (1) limit 0",
    ] {
        assert!(
            db.execute_one(sql)
                .unwrap_err()
                .contains("incompatible VALUES")
        );
    }
    db.execute_one(r"values (blob 'b'), ('\xGG') limit 0")
        .unwrap();
    assert!(
        db.execute_one(r"create table t as select * from (values (blob 'b'), ('\xGG')) t(b)")
            .unwrap_err()
            .contains("Invalid hex escape")
    );
    assert_eq!(
        db.execute_one(r"values (null), (null::blob), ('\x00\xFF')")
            .unwrap()
            .rows,
        [vec![Null], vec![Null], vec![Blob(vec![0, 255].into())]]
    );
}

#[test]
fn binary_union_resolves_values_before_ordering_and_projection() {
    let mut db = Session::default();
    for sql in [
        r"values (blob 'b'), ('\x61') union all select blob 'c'",
        r"select '\x61'::varchar union all values (blob 'c'), (blob 'b')",
    ] {
        let query = format!("select typeof(b||b), b||b from ({sql}) t(b) order by 2");
        assert_eq!(
            db.execute_one(&query).unwrap().rows,
            b"abc".map(|b| vec![Text("BLOB".into()), Blob(vec![b; 2].into())])
        );
    }
    assert_eq!(
        db.execute_one(r"select blob 'a' in (select '\x61' union all select blob 'b')")
            .unwrap()
            .rows,
        [vec![Value::Bool(true)]]
    );
    for sql in [
        "values ('a'), (blob 'b') union all select blob 'c'",
        "values (blob 'a'), ('b'::varchar) union all select blob 'c'",
        r"select blob 'a' union all select '\xGG'",
        "select blob 'a' union all select 1",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn binary_comparisons_decode_escapes_and_distinguish_typed_text() {
    let mut db = Session::default();
    let rows = db
        .execute_one(
            r"select '\x61'=b, b<'\x62', b between '\x61' and '\x62',
                 '\x61' between b and blob 'z', b = '\x61'::varchar
          from (select blob 'a' b) t where b='a'",
        )
        .unwrap()
        .rows;
    assert_eq!(rows, [vec![Value::Bool(true); 5]]);
    for sql in [
        r"select blob 'a' = '\xGG'",
        "select blob 'a' < 'b'::varchar",
        "select blob 'a' between 'a'::varchar and 'z'",
        "select 'a' between 'a' and blob 'b'",
    ] {
        assert!(db.execute_one(sql).is_err(), "{sql}");
    }
}

#[test]
fn concatenation_in_both_between_bounds() {
    let rows = Session::default()
        .execute_one(
            r"select blob 'ab' between blob 'a'||blob 'a' and blob 'a'||blob 'c', 'x'||1+2",
        )
        .unwrap()
        .rows;
    assert_eq!(rows[0], [Value::Bool(true), Text("x3".into())]);
}

#[test]
fn described_blob_defaults_can_be_reused() {
    let mut db = Session::default();
    db.execute_one(r"create table t(i int default octet_length(blob 'a''\xff'))")
        .unwrap();
    let info = db.execute_one("describe t").unwrap();
    let Text(default) = &info.rows[0][4] else {
        panic!("missing default")
    };
    assert_eq!(
        db.execute_one(&format!("select {default}")).unwrap().rows[0],
        [BigInt(3)]
    );
}

#[test]
fn every_byte_round_trips_through_storage_and_text() {
    let mut db = Session::default();
    let bytes: Vec<u8> = (0..=255).collect();
    let escapes: String = bytes.iter().map(|b| format!("\\x{b:02x}")).collect();
    db.execute(&format!(
        "create table t(b bytea); insert into t values (null); update t set b=blob'{escapes}'"
    ))
    .unwrap();
    let result = db
        .execute_one("select b, b::varchar::bytea, octet_length(b) from t")
        .unwrap();
    let expected = Blob(bytes.into());
    assert_eq!(result.rows[0], [expected.clone(), expected, BigInt(256)]);
    let result = db
        .execute_one(r"select blob '\x00\x22\x27\x41\x5c\x7f\x80\xff'::varchar")
        .unwrap();
    assert_eq!(
        result.rows[0],
        [Text(r"\x00\x22\x27A\x5C\x7F\x80\xFF".into())]
    );
}

#[test]
fn bytes_and_rendered_text_have_different_concat_semantics() {
    let mut db = Session::default();
    db.execute(r"create table t(b blob); insert into t values ('\xff'), (null)")
        .unwrap();
    let rows = db
        .execute_one(
            r"select b || bytea '\x00', typeof(b||b), b||'!'::varchar,
        concat(b,null,b), typeof(concat(b,b)), octet_length(b) from t order by 6 nulls last",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows[0],
        [
            Blob(Box::new([255, 0])),
            Text("BLOB".into()),
            Text(r"\xFF!".into()),
            Text(r"\xFF\xFF".into()),
            Text("VARCHAR".into()),
            BigInt(1)
        ]
    );
    assert_eq!(
        rows[1],
        [
            Null,
            Text("BLOB".into()),
            Null,
            Text(String::new()),
            Text("VARCHAR".into()),
            Null
        ]
    );
}

#[test]
fn length_counts_decoded_literal_bytes_and_checks_input_types() {
    let mut db = Session::default();
    let row = db
        .execute_one(
            r"select octet_length(blob '\xFF'), octet_length(blob ''), octet_length(null::blob)",
        )
        .unwrap();
    assert_eq!(row.rows[0], [BigInt(1), BigInt(0), Null]);
    for arg in ["'a'", "null", "'a'::varchar"] {
        assert!(
            db.execute_one(&format!("select octet_length({arg})"))
                .is_err()
        );
    }
    db.execute_one("create table empty_t(i int)").unwrap();
    assert!(
        db.execute_one("select octet_length(i) from empty_t")
            .is_err()
    );
}

#[test]
fn malformed_escapes_do_not_partially_insert() {
    let mut db = Session::default();
    db.execute_one("create table t(b blob)").unwrap();
    for invalid in [r"\", r"\x", r"\x1", r"\xg2", r"\x0Z", r"\X22", "é"] {
        assert!(
            db.execute_one(&format!("insert into t values ('ok'), ('{invalid}')"))
                .is_err()
        );
    }
    assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
}

#[test]
fn self_insert_uses_maximum_byte_length_before_append() {
    let mut db = Session::default();
    db.execute(r"create table t(b bytea); insert into t values (''), ('\x80')")
        .unwrap();
    for source in [
        "t cross join (select max(octet_length(b)) as n from t) m where octet_length(b)=m.n",
        "t where octet_length(b)=(select max(octet_length(b)) from t)",
    ] {
        for _ in 0..3 {
            db.execute_one(&format!("insert into t select b||b from {source}"))
                .unwrap();
        }
    }
    let rows = db
        .execute_one("select octet_length(b) from t order by 1")
        .unwrap()
        .rows;
    assert_eq!(rows, [0, 1, 2, 4, 8, 16, 32, 64].map(|n| vec![BigInt(n)]));
}

#[test]
fn binary_membership_uses_decoded_bytes() {
    let rows = Session::default()
        .execute_one(
            r"select blob '\xff' in (values (blob 'a'), ('\xFF')),
                     blob 'ab' in (blob 'a'||blob 'b', blob 'x')",
        )
        .unwrap()
        .rows;
    assert_eq!(rows[0], [Value::Bool(true), Value::Bool(true)]);
}

#[test]
fn grouping_and_order_use_unsigned_bytes() {
    let rows = Session::default()
        .execute_one(
            r"select b, count(*) from
        (values (blob '\xff'), (blob 'z'), (blob '\x7a'), (blob '\x00')) t(b)
        group by b order by b",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Blob(Box::new([0])), BigInt(1)],
            vec![Blob(Box::new([122])), BigInt(2)],
            vec![Blob(Box::new([255])), BigInt(1)]
        ]
    );
}

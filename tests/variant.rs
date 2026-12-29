use pointer::{Session, Value::*};

#[test]
fn stored_variant_tags_and_nulls() {
    let mut db = Session::default();
    db.execute(
        "create table v(x variant);
        insert into v values (1::tinyint), (1.00::decimal(5,2)), ('001'), (null)",
    )
    .unwrap();
    let out = db
        .execute_one("select typeof(x), variant_typeof(x), x::varchar from v")
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![
                Text("VARIANT".into()),
                Text("INT8".into()),
                Text("1".into())
            ],
            vec![
                Text("VARIANT".into()),
                Text("DECIMAL(5, 2)".into()),
                Text("1.00".into())
            ],
            vec![
                Text("VARIANT".into()),
                Text("VARCHAR".into()),
                Text("001".into())
            ],
            vec![Text("VARIANT".into()), Text("VARIANT_NULL".into()), Null],
        ]
    );
}

#[test]
fn variant_conversion_is_atomic() {
    let mut db = Session::default();
    assert!(
        db.execute_one("select [['bad'],['2']]::variant::integer[][]")
            .is_err()
    );
    let out = db
        .execute_one(
            "select try_cast([['bad'],['2']]::variant as integer[][]),
        try_cast({'a':'bad'}::variant as struct(a boolean)), try_cast(300::variant as tinyint),
        try_cast('42'::variant as int), true::variant::int",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Null, Null, Null, Int(42), Int(1)]]);
}

#[test]
fn variant_paths_and_comparison_classes() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select variant_typeof(v.a[1]), v.a[2] is null, v.b is null,
        ('{\"a\":1}'::variant).a is null from (select {'a':[1,null]}::variant as v)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Text("INT32".into()),
            Bool(true),
            Bool(true),
            Bool(true)
        ]]
    );
    let out = db
        .execute_one(
            "select count(distinct v) from (values (1::variant),
        (1.00::variant), (1::float::variant), (1::double::variant), ('1'::variant),
        (true::variant), (null::variant)) t(v)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(4)]]);
}

#[test]
fn variant_object_order() {
    let mut db = Session::default();
    let out = db.execute_one("select variant_typeof(v), variant_extract(v, 'b')::int, v = {'a':1,'b':2}::variant from (select {'b':2,'a':1}::variant v)").unwrap();
    assert_eq!(
        out.rows,
        [vec![Text("OBJECT(a, b)".into()), Int(2), Bool(true)]]
    );
}

#[test]
fn map_entries_keep_order_tags_and_nulls() {
    let out = Session::default()
        .execute_one(
            "select variant_typeof(v), variant_typeof(v[1]), v[1].key::varchar,
                variant_typeof(v[1].value), v[2].key::varchar, v[2].value is null,
                variant_typeof(map()::variant)
         from (select map(['b','a'], [1::tinyint,null])::variant v)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Text("ARRAY(2)".into()),
            Text("OBJECT(key, value)".into()),
            Text("b".into()),
            Text("INT8".into()),
            Text("a".into()),
            Bool(true),
            Text("ARRAY(0)".into())
        ]]
    );
}

#[test]
fn text_is_not_parsed_until_an_explicit_list_cast() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select variant_typeof(v), v[1] is null, (v::int[])[2],
                '[[1],[2,null]]'::variant::int[][]::varchar,
                try_cast('[1,bad]'::variant as int[]),
                try_cast('[1,[2]'::variant as int[][]),
                try_cast('[1,2147483648]'::variant as int[])
         from (select '[1,2]'::variant v)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Text("VARCHAR".into()),
            Bool(true),
            Int(2),
            Text("[[1], [2, NULL]]".into()),
            Null,
            Null,
            Null
        ]]
    );
    assert!(db.execute_one("select '[1,bad]'::variant::int[]").is_err());
}

#[test]
fn checked_radix_casts_respect_integer_width() {
    let mut db = Session::default();
    let out = db
        .execute_one(
            "select '0xff'::variant::integer, '0X1_F'::variant::utinyint,
            '0xffffffffffffffffffffffffffffffff'::variant::uhugeint,
            try_cast('0xff'::variant as tinyint), try_cast('0x100'::variant as utinyint),
            try_cast('0xzz'::variant as int), try_cast('-0xff'::variant as int)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Int(255),
            UTinyInt(31),
            UHugeInt(u128::MAX),
            Null,
            Null,
            Null,
            Null
        ]]
    );
    assert!(db.execute_one("select '0xff'::variant::tinyint").is_err());
}

#[test]
fn variant_paths_preserve_case_without_changing_column_binding() {
    let out = Session::default()
        .execute_one(
            "select v.a is null, v.A::int, (t.V).A::int, v['A']::int,
                variant_typeof(v.A) from (select {'A':42}::variant v) t",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![
            Bool(true),
            Int(42),
            Int(42),
            Int(42),
            Text("INT32".into())
        ]]
    );
}

#[test]
fn qualified_projection_names_still_fold() {
    let out = Session::default()
        .execute_one("select a from (select t.A from (values (42)) t(a))")
        .unwrap();
    assert_eq!(out.rows, [vec![Int(42)]]);
}

#[test]
fn direct_values_preserve_integer_tags_in_reordered_targets() {
    let mut db = Session::default();
    db.execute(
        "create table v(i int, x variant);
        insert into v(x,i) values (1::tinyint,1), (2::smallint,2)",
    )
    .unwrap();
    let out = db
        .execute_one("select variant_typeof(x) from v order by i")
        .unwrap();
    assert_eq!(
        out.rows,
        [vec![Text("INT8".into())], vec![Text("INT16".into())]]
    );
}

#[test]
fn mixed_comparisons_canonicalize_objects() {
    let out = Session::default()
        .execute_one(
            "select case v when {'b':2,'a':1} then 1 else 0 end,
                nullif({'b':2,'a':1}, v) is null,
                v between {'b':2,'a':1} and {'b':2,'a':1}
        from (select {'b':2,'a':1}::variant v)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(1), Bool(true), Bool(true)]]);
}

#[test]
fn quoted_list_elements_round_trip() {
    let out = Session::default()
        .execute_one(
            r"select ['a''b','a\b','a,b']::varchar::variant::varchar[] = ['a''b','a\b','a,b']",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Bool(true)]]);
}

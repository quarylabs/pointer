use pointer::{Session, Value::*};

#[test]
fn text_length_sums_preserve_nulls_unicode_and_duplicates() {
    let mut db = Session::default();
    db.execute_one("create table t(i bigint, s varchar)")
        .unwrap();
    let query = "select sum(i), sum(length(s)), sum(bit_length(s)) from t";
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![Null, Null, Null]]
    );
    db.execute_one("insert into t values (1, null)").unwrap();
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![HugeInt(1), Null, Null]]
    );
    db.execute_one("insert into t values (2, '')").unwrap();
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![HugeInt(3), HugeInt(0), HugeInt(0)]]
    );
    db.execute_one("insert into t values (3, 'é🦆'), (4, 'é🦆')")
        .unwrap();
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![HugeInt(10), HugeInt(4), HugeInt(96)]]
    );
    assert_eq!(
        db.execute_one("select sum(distinct length(s)), sum(length(upper(s))) from t")
            .unwrap()
            .rows,
        [vec![HugeInt(2), HugeInt(4)]]
    );
}

#[test]
fn text_arguments_participate_in_random_stream_order() {
    let results = Session::default()
        .execute(
            "set threads=1; select setseed(0.42);
             select upper(if(random() > 0.7,'y','n')), random() from range(2)",
        )
        .unwrap();
    assert_eq!(
        results[2].rows,
        [
            vec![Text("Y".into()), Real(0.44176862017860546)],
            vec![Text("N".into()), Real(0.329703331670152)],
        ]
    );
}

#[test]
fn text_calls_distinguish_merged_and_qualified_using_keys() {
    let result = Session::default()
        .execute_one(
            "select upper(k), length(a.k), lower(b.k) from (values ('a')) a(k)
             full join (values ('b')) b(k) using(k) order by 1",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Text("A".into()), BigInt(1), Null],
            vec![Text("B".into()), Null, Text("b".into())],
        ]
    );
}

#[test]
fn text_calls_bind_qualify_aliases_and_narrow_counts() {
    let result = Session::default()
        .execute_one(
            "select s as label, concat(null,s,1::smallint) as tag
             from (values ('a'), ('b'), (null)) t(s)
             qualify row_number() over () > 0 and repeat(label,2::tinyint) = 'aa'",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Text("a".into()), Text("a1".into())]]);
}

#[test]
fn describe_keeps_text_default_expression() {
    let mut db = Session::default();
    db.execute_one("create table t(s varchar default (upper('abc') || '!'))")
        .unwrap();
    let result = db.execute_one("describe t").unwrap();
    assert_eq!(result.rows[0][4], Text("(upper('abc') || '!')".into()));
}

#[test]
fn null_length_keeps_bigint_width_in_conditionals() {
    let result = Session::default()
        .execute_one("select coalesce(upper(null), length(null), 2147483647) + 1")
        .unwrap();
    assert_eq!(result.rows, [vec![BigInt(2147483648)]]);
}

#[test]
fn null_concat_allows_numeric_fallbacks() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select coalesce(null || null, 42), ifnull(null || 'z', 1), ifnull('z' || null, 2)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(42), Int(1), Int(2)]]);
    let typed = db
        .execute_one("select coalesce(null::varchar || 'z', 42), ifnull(upper(null), 1::tinyint)")
        .unwrap();
    assert_eq!(typed.rows, [vec![Int(42), TinyInt(1)]]);
    assert!(db.execute_one("select coalesce('a' || 'z', 42)").is_err());
}

#[test]
fn position_separator_is_not_a_membership_predicate() {
    let result = Session::default()
        .execute_one(
            "select position('é' || 'x' in ('🦆éx')),
                    position('x' in '🦆éx') in (1,3),
                    position(if('a' in ('a'), 'x', 'q') in '🦆éx')",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![BigInt(2), Bool(true), BigInt(3)]]);
}

#[test]
fn searches_count_characters_not_bytes() {
    let result = Session::default()
        .execute_one(
            "select position('x' in '🦆éx'), instr('ab',''), strpos('ab','z'),
         len('🦆é'), bit_length('🦆é'), '🦆é' ^@ '🦆', suffix('hello',''),
         contains('Hello','h'), ends_with('abc','c')",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            BigInt(3),
            BigInt(1),
            BigInt(0),
            BigInt(2),
            BigInt(48),
            Bool(true),
            Bool(true),
            Bool(false),
            Bool(true)
        ]]
    );
}

#[test]
fn replace_preserves_non_overlapping_matches_and_nulls() {
    let result = Session::default()
        .execute_one(
            "select replace(s, p, r), replace(upper(s), upper(p), lower(r))
             from (values ('🦆xy','🦆',''), ('abab','ab',''), ('aaa','aa','B'),
                          ('ab','abc',''), ('abc','',null), (null,'a','b')) t(s,p,r)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![Text("xy".into()), Text("XY".into())],
            vec![Text(String::new()), Text(String::new())],
            vec![Text("Ba".into()), Text("bA".into())],
            vec![Text("ab".into()), Text("AB".into())],
            vec![Null, Null],
            vec![Null, Null],
        ]
    );
}

#[test]
fn strict_text_calls_propagate_null_unlike_concat() {
    let result = Session::default()
        .execute_one(
            "select upper(null), starts_with(null,''), instr('x',null),
         null || 'x', concat(null,'x'), replace('aaa','aa','b'),
         replace('abc','','x'), repeat('abc',-1), ucase('é') || lcase('Ö'), repeat('x','2')",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Null,
            Null,
            Null,
            Null,
            Text("x".into()),
            Text("ba".into()),
            Text("abc".into()),
            Text(String::new()),
            Text("Éö".into()),
            Text("xx".into())
        ]]
    );
}

#[test]
fn calls_bind_columns_and_preserve_output_types() {
    let mut db = Session::default();
    db.execute(
        "create table t(s string); insert into t values ('é'),('é'),('b');
        create table results as select length(s) as n, prefix(s,'é') as p,
        repeat(s,2) as v from t where contains(s,'é') group by s",
    )
    .unwrap();
    assert_eq!(
        db.execute_one("select * from results").unwrap().rows,
        [vec![BigInt(1), Bool(true), Text("éé".into())]]
    );
    for invalid in [
        "select upper(1) from t where false",
        "select length(s,1) from t",
        "select contains(null,null)",
        "select position('a','b')",
        "select replace('x','y')",
        "select repeat('x','2'::varchar)",
        "select repeat('x',2::hugeint)",
        "select repeat('xy',9223372036854775807)",
        "select replace('aaa','a',repeat('x',6000000))",
    ] {
        assert!(db.execute_one(invalid).is_err(), "{invalid}");
    }
}

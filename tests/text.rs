use pointer::{Session, Value::*};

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

#[test]
fn methods_bind_before_unary_minus() {
    let result = Session::default()
        .execute_one("select -2 .abs(), (-2).abs()")
        .unwrap();
    assert_eq!(result.rows, [vec![Int(-2), Int(2)]]);
}

#[test]
fn methods_bind_the_receiver_before_chaining() {
    let result = Session::default()
        .execute_one(
            "select a.y.abs() + b.y.abs(), a.abs, s.lower().trim().replace('a','b').repeat('2')
             from (values (-2, 7, ' A ')) a(y,abs,s), (values (-3)) b(y)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(5), Int(7), Text("bb".into())]]);
}

#[test]
fn methods_preserve_nulls_and_trim_only_space_separators() {
    let result = Session::default()
        .execute_one(
            "select trim('\u{a0}X\u{3000}'), (' \tX\n ').trim(), (null::varchar).trim().lower()",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Text("X".into()), Text("\tX\n".into()), Null]]
    );
}

#[test]
fn methods_do_not_drop_qualifiers_or_extra_arguments() {
    for sql in [
        "select missing.y.abs() from (values (-2)) a(y)",
        "select y.abs() from (values (-2)) a(y), (values (-3)) b(y)",
        "select y.abs(1) from (values (-2)) a(y)",
        "select y.nosuchfunc() from (values (-2)) a(y)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

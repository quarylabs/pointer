use pointer::{Session, Value::*};

#[test]
fn untyped_null_concat_allows_numeric_fallbacks() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select coalesce(null || null, 42), ifnull(null || 'z', 1), ifnull('z' || null, 2)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(42), Int(1), Int(2)]]);
    assert!(
        db.execute_one("select coalesce(null::varchar || 'z', 42)")
            .is_err()
    );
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
fn strict_text_calls_propagate_null_unlike_concat() {
    let result = Session::default()
        .execute_one(
            "select upper(null), starts_with(null,''), instr('x',null),
         null || 'x', concat(null,'x'), replace('aaa','aa','b'),
         replace('abc','','x'), repeat('abc',-1), ucase('é') || lcase('Ö')",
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
            Text("Éö".into())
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
        "select repeat('x','2')",
        "select repeat('xy',9223372036854775807)",
        "select replace('aaa','a',repeat('x',6000000))",
    ] {
        assert!(db.execute_one(invalid).is_err(), "{invalid}");
    }
}

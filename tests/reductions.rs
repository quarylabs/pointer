use pointer::{Session, Value::*};

#[test]
fn interleaved_groups_keep_separate_state_after_filtering() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select k, first(v), last(v), any_value(v), avg(v), product(v), max(v),
         bool_and(v>1), bool_or(v>1), string_agg(v, ':'), arg_min(v,n), arg_max(v,n)
         from (values (1,0,0),(1,NULL,1),(2,NULL,2),(3,5,3),(1,1,4),
                      (3,NULL,5),(1,3,6),(2,NULL,7)) t(k,v,n)
         where n>0 group by k order by k",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [
            vec![
                Int(1),
                Null,
                Int(3),
                Int(1),
                Real(2.),
                Real(3.),
                Int(3),
                Bool(false),
                Bool(true),
                Text("1:3".into()),
                Int(1),
                Int(3)
            ],
            vec![
                Int(2),
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null,
                Null
            ],
            vec![
                Int(3),
                Int(5),
                Null,
                Int(5),
                Real(5.),
                Real(5.),
                Int(5),
                Bool(true),
                Bool(true),
                Text("5".into()),
                Int(5),
                Int(5)
            ],
        ]
    );
}

#[test]
fn no_rows_and_all_nulls() {
    let mut db = Session::default();
    let sql = "select first(v), last(v), any_value(v), avg(v), product(v), max(v),
         bool_or(v=0), bool_and(v=0), string_agg(v), arg_min(v,1), arg_max(1,v)
         from (values (null::int)) t(v)";
    for suffix in ["", " where v=1"] {
        assert_eq!(
            db.execute_one(&format!("{sql}{suffix}")).unwrap().rows,
            [vec![Null; 11]]
        );
    }
    assert!(
        db.execute_one(&format!("{sql} where v=1 group by v"))
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn order_ties_null_keys_and_literal_delimiters() {
    let mut db = Session::default();
    let result = db
        .execute_one(
            "select arbitrary(v), last(v), any_value(v), min_by(v,n), max_by(v,n),
         group_concat(v), string_agg(v,NULL), mean(n), product(n)
         from (values (NULL,0),('',NULL),('x',1),('y',1),('z',4),(NULL,9)) t(v,n)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Null,
            Null,
            Text(String::new()),
            Text("x".into()),
            Text("z".into()),
            Text(",x,y,z".into()),
            Null,
            Real(3.),
            Real(0.)
        ]]
    );
}

#[test]
fn validates_before_scanning_and_rejects_unsupported_modifiers() {
    let mut db = Session::default();
    for call in [
        "avg('x')",
        "bool_or(1)",
        "arg_max(i,missing)",
        "first(i order by i)",
        "avg(distinct i)",
        "product()",
        "string_agg(i,i)",
        "last(*)",
    ] {
        assert!(
            db.execute_one(&format!("select {call} from range(0) t(i)"))
                .is_err(),
            "{call}"
        );
    }
}

#[test]
fn numeric_winners_use_the_declared_double_type() {
    let result = Session::default()
        .execute_one(
            "select first(i), last(i), any_value(i), arg_min(i,i), arg_max(i,i)
         from (values (1),(2::double),(3)) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![Real(1.), Real(3.), Real(1.), Real(1.), Real(3.)]]
    );
}

#[test]
fn wide_integer_averages_round_after_division() {
    let result = Session::default()
        .execute_one(
            "select avg(i), avg(-i::hugeint), avg(i+2)
             from (values (9007199254740993),(0),(0)) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Real(3002399751580331.),
            Real(-3002399751580331.),
            Real(3002399751580333.)
        ]]
    );
}

#[test]
fn wide_integer_averages_preserve_precision_until_division() {
    let result = Session::default()
        .execute_one(
            "select avg(i), avg(i::hugeint), avg(i::double), count(distinct i), sum(i), arg_max(i,-i)
             from (values (9007199254740992),(1),(-9007199254740992)) t(i)",
        )
        .unwrap();
    assert_eq!(
        result.rows,
        [vec![
            Real(1. / 3.),
            Real(1. / 3.),
            Real(0.),
            BigInt(3),
            HugeInt(1),
            BigInt(-9007199254740992)
        ]]
    );
}

#[test]
fn direct_integer_reductions_match_filtered_scan() {
    let mut db = Session::default();
    db.execute("create table numbers(i bigint); insert into numbers values (NULL), (-4), (9007199254740993), (4)").unwrap();
    let query = "select min(i), max(i), avg(i), count(*), count(i), sum(i) from numbers";
    for suffix in ["", " where i is null or i is not null"] {
        let result = db.execute_one(&format!("{query}{suffix}")).unwrap();
        assert_eq!(
            result.rows,
            [vec![
                BigInt(-4),
                BigInt(9007199254740993),
                Real(3002399751580331.),
                BigInt(4),
                BigInt(3),
                HugeInt(9007199254740993)
            ]]
        );
    }
    let nulls = db
        .execute_one(
            "select min(i), max(i), avg(i), count(*), count(i) from (values (null),(null)) t(i)",
        )
        .unwrap();
    assert_eq!(nulls.rows, [vec![Null, Null, Null, BigInt(2), BigInt(0)]]);
}

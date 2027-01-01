use pointer::{Session, Value::*};

#[test]
fn division_is_bound_per_statement_not_per_batch() {
    let mut db = Session::default();
    let result = db
        .execute(
            "select 3/2, 3//2;
         set integer_division = true;
         select 3/2, -3/2, 3/-2, -3/-2, 3.0/2, 3/2.0, 3//2, null/2;
         select i/2 from range(7/2) t(i) where i/2 = 0 order by 1;
         reset integer_division;
         select 3/2, 3//2",
        )
        .unwrap();
    assert_eq!(result[0].rows, [vec![Real(1.5), Int(1)]]);
    assert_eq!(
        result[2].rows,
        [vec![
            Int(1),
            Int(-1),
            Int(-1),
            Int(1),
            Real(1.5),
            Real(1.5),
            Int(1),
            Null
        ]]
    );
    assert_eq!(result[3].rows, [vec![BigInt(0)], vec![BigInt(0)]]);
    assert_eq!(result[5].rows, result[0].rows);
}

#[test]
fn prepared_operators_keep_their_mode_but_arguments_use_the_callers() {
    let mut db = Session::default();
    let result = db
        .execute(
            "prepare fractional as select 3/2, $1/2, $2;
         set integer_division = true;
         prepare integral as select -3/2, $1/2, $2;
         execute fractional(3, 3/2);
         reset integer_division;
         execute integral(3, 3/2)",
        )
        .unwrap();
    assert_eq!(result[3].rows, [vec![Real(1.5), Real(1.5), Int(1)]]);
    assert_eq!(result[5].rows, [vec![Int(-1), Int(1), Real(1.5)]]);
}

#[test]
fn builtins_use_floating_division_but_their_arguments_use_session_division() {
    let mut db = Session::default();
    db.execute_one("set integer_division = true").unwrap();
    assert_eq!(
        db.execute_one(
            "select 3/2, weighted_avg(x, w), wavg(x/2,w), fdiv(-3,2)
         from (values (1,1), (2,1), (null, 9), (9, null)) t(x,w)"
        )
        .unwrap()
        .rows,
        [vec![Int(1), Real(1.5), Real(0.5), Real(-2.0)]]
    );
    assert_eq!(db.execute_one(
        "select k, weighted_avg(x,w) from (values (1,null,1),(2,1,1),(2,2,2)) t(k,x,w) group by k order by k"
    ).unwrap().rows, [vec![Int(1), Null], vec![Int(2), Real(5.0/3.0)]]);
    assert!(
        db.execute_one("select x, weighted_avg(x,w) from (values (1,1)) t(x,w)")
            .is_err()
    );
}

#[test]
fn local_overrides_shadow_the_shared_default_until_reset() {
    let mut db = Session::default();
    let mut other = db.connect();
    let query = "select current_setting('integer_division'), 3/2";
    db.execute_one("pragma integer_division=on").unwrap();
    assert_eq!(
        other.execute_one(query).unwrap().rows,
        [vec![Bool(false), Real(1.5)]]
    );
    db.execute_one("set global integer_division=true").unwrap();
    assert_eq!(
        other.execute_one(query).unwrap().rows,
        [vec![Bool(true), Int(1)]]
    );
    other
        .execute_one("set session integer_division to 'false'")
        .unwrap();
    assert!(other.execute_one("set integer_division='invalid'").is_err());
    assert_eq!(
        other.execute_one(query).unwrap().rows,
        [vec![Bool(false), Real(1.5)]]
    );
    other.execute_one("reset integer_division").unwrap();
    assert_eq!(
        other.execute_one(query).unwrap().rows,
        [vec![Bool(true), Int(1)]]
    );
    other.execute_one("reset global integer_division").unwrap();
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![Bool(true), Int(1)]]
    );
    db.execute_one("set integer_division=default").unwrap();
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![Bool(false), Real(1.5)]]
    );
}

#[test]
fn regex_group_indexes_resolve_after_the_statement_mode() {
    let mut db = Session::default();
    let query = "select regexp_extract('ab','(a)(b)',cast(3/2 as int))";
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![Text("b".into())]]
    );
    db.execute_one("set integer_division=true").unwrap();
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [vec![Text("a".into())]]
    );
}

#[test]
fn fdiv_preserves_float_precision() {
    let mut db = Session::default();
    assert_eq!(
        db.execute_one("select fdiv(3::float,2::float) + 16777216::float")
            .unwrap()
            .rows,
        [vec![Float(16777216.0)]]
    );
}

#[test]
fn invalid_capture_indexes_preserve_prepared_statements_and_prior_autocommits() {
    let mut db = Session::default();
    db.execute("create table t(i int); prepare p as select 42")
        .unwrap();
    let invalid = "select regexp_extract('a','a',10)";
    assert!(
        db.execute(&format!("insert into t values (1); {invalid}"))
            .is_err()
    );
    assert_eq!(
        db.execute_one("select * from t").unwrap().rows,
        [vec![Int(1)]]
    );
    assert!(db.execute_one(&format!("prepare p as {invalid}")).is_err());
    assert_eq!(db.execute_one("execute p").unwrap().rows, [vec![Int(42)]]);
    db.execute("set integer_division=true; prepare p as select regexp_extract('a','(a)',3/2); reset integer_division").unwrap();
    assert_eq!(
        db.execute_one("execute p").unwrap().rows,
        [vec![Text("a".into())]]
    );
}

#[test]
fn scalar_subqueries_are_independent_of_aggregate_input_rows() {
    let mut db = Session::default();
    let result = db
        .execute(
            "set integer_division = true;
        select (select 3/2)+1, count(*) from range(3)",
        )
        .unwrap();
    assert_eq!(result[1].rows, [vec![Int(2), BigInt(3)]]);
    assert!(
        db.execute_one("select i+(select 1), count(*) from range(3) t(i)")
            .is_err()
    );
}

#[test]
fn constant_branches_use_the_statement_division_mode() {
    let mut db = Session::default();
    let result = db
        .execute(
            "select case when 4/2=2 then 7 else (select i from range(2) t(i)) end;
        set integer_division=true;
        select if(3/2=1, 7, (select i from range(2) t(i)));
        reset integer_division;
        select case 3/2 when 1 then (select i from range(2) t(i)) else 7 end",
        )
        .unwrap();
    for i in [0, 2, 4] {
        assert_eq!(result[i].rows, [vec![BigInt(7)]]);
    }
    assert!(
        db.execute_one("select if(3/2=1, 7, (select i from range(2) t(i)))")
            .is_err()
    );
}

#[test]
fn global_changes_cannot_split_a_statement_division_snapshot() {
    let mut db = Session::default();
    let mut writer = db.connect();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            for _ in 0..100 {
                writer
                    .execute("set global integer_division=true; reset global integer_division")
                    .unwrap();
            }
        });
        for _ in 0..100 {
            let result = db
                .execute_one("select current_setting('integer_division'), 3/2")
                .unwrap();
            assert!(matches!(
                result.rows[0].as_slice(),
                [Bool(true), Int(1)] | [Bool(false), Real(1.5)]
            ));
        }
    });
}

#[test]
fn division_rebinding_shares_the_seeded_connection_and_skips_pruned_weights() {
    let result = Session::default()
        .execute(
            "set threads=1; select setseed(0.42); set integer_division=true;
         select random()/1, 3/2;
         prepare p as select random()/1, 3/2; reset integer_division; execute p;
         select setseed(0.42);
         select exists(select weighted_avg(i, random()) from range(2) t(i));
         select random()/1, count(*) from range(2)",
        )
        .unwrap();
    assert_eq!(result[3].rows, [vec![Real(0.747204143391125), Int(1)]]);
    assert_eq!(result[6].rows, [vec![Real(0.44176862017860546), Int(1)]]);
    assert_eq!(result[8].rows, [vec![Bool(true)]]);
    assert_eq!(result[9].rows, [vec![Real(0.747204143391125), BigInt(2)]]);
}

#[test]
fn volatile_weighted_average_arguments_have_independent_macro_streams() {
    let result = Session::default()
        .execute(
            "set threads=1; set integer_division=true; select setseed(0.42);
         select weighted_avg(i,random()) from range(2) t(i);
         select random(); select setseed(0.42);
         select wavg(random(),random()) from range(2);
         select random()",
        )
        .unwrap();
    assert_eq!(result[3].rows, [vec![Real(0.873167716220523)]]);
    assert_eq!(result[4].rows, [vec![Real(0.18256470778688086)]]);
    assert_eq!(result[6].rows, [vec![Real(0.6920731721463186)]]);
    assert_eq!(result[7].rows, [vec![Real(0.5688225259302077)]]);
}

#[test]
fn weighted_average_expands_independent_scalar_inputs() {
    let result = Session::default()
        .execute(
            "set threads=1; set integer_division=true; select setseed(0.42);
         select weighted_avg(i,(select random())) from range(2) t(i);
         select random(); select setseed(0.42);
         select wavg((select random()),(select random())) from range(2);
         select random(); select setseed(0.42);
         prepare wr as select weighted_avg(i+?,(select random())+?) from range(2) t(i);
         execute wr(1,2); select random()",
        )
        .unwrap();
    assert_eq!(result[3].rows, [vec![Real(0.2956144074453835)]]);
    assert_eq!(result[4].rows, [vec![Real(0.18256470778688086)]]);
    assert_eq!(result[6].rows, [vec![Real(0.4691924309666938)]]);
    assert_eq!(result[7].rows, [vec![Real(0.5688225259302077)]]);
    assert_eq!(result[10].rows, [vec![Real(1.3332292538503387)]]);
    assert_eq!(result[11].rows, [vec![Real(0.18256470778688086)]]);
}

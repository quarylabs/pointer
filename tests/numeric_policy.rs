use pointer::{
    Session,
    Value::{self, *},
};

fn row(db: &mut Session, sql: &str) -> Vec<Value> {
    db.execute_one(sql).unwrap().rows.remove(0)
}

#[test]
fn floored_modulo() {
    let mut db = Session::default();
    assert_eq!(
        row(
            &mut db,
            "select fmod(10,3), fmod(10,-3), fmod(-10,3), fmod(-10,-3), mod(-10,3), fmod(1e18,3)"
        ),
        [Real(1.), Real(-2.), Real(2.), Real(-1.), Int(-1), Real(1.)]
    );
    assert_eq!(
        row(
            &mut db,
            "select fmod(16777217,3::float), fmod(9007199791611905::bigint,3::float), fmod(-3::float,2::double)"
        ),
        [Float(1.), Float(0.), Real(1.)]
    );
    assert_eq!(
        row(
            &mut db,
            "select fmod(null,0), fmod(1,null), fmod(null,null)"
        ),
        [Null, Null, Null]
    );
    assert_eq!(row(&mut db, "select fmod(-4,2)")[0].to_string(), "0.0");
    assert_eq!(
        db.execute_one("select fmod(x,y) from (values (10,-3),(-10,3),(null,0)) t(x,y)")
            .unwrap()
            .rows,
        [vec![Real(-2.)], vec![Real(2.)], vec![Null]]
    );
    assert_eq!(
        row(
            &mut db,
            "select regexp_extract('ab','(a)(b)',fmod(16777217,3::float)::int)"
        ),
        [Text("a".into())]
    );
    assert!(db.execute_one("select fmod(true,2)").is_err());
}

#[test]
fn zero_policy_matrix() {
    for ieee in [true, false] {
        for errors in [true, false] {
            let mut db = Session::default();
            db.execute(&format!(
                "set ieee_floating_point_ops={ieee}; set error_on_division_by_zero={errors}"
            ))
            .unwrap();
            for expr in [
                "4//0",
                "4%0",
                "mod(4,0)",
                "divide(4,0)",
                "4::float//0",
                "1::double//(-0.0)",
            ] {
                let sql = format!("select {expr}");
                if errors {
                    assert_eq!(db.execute_one(&sql).unwrap_err(), "Division by zero");
                } else {
                    assert_eq!(row(&mut db, &sql), [Null]);
                }
            }
            for expr in [
                "fmod(1,0)",
                "fmod(0::float,-0::float)",
                "4/0",
                "0/0",
                "1::float%0",
                "mod(1,0::float)",
                "1::double%(-0.0)",
            ] {
                let sql = format!("select {expr}");
                if ieee {
                    let value = row(&mut db, &sql).remove(0);
                    if expr == "4/0" {
                        assert_eq!(value, Real(f64::INFINITY));
                    } else {
                        assert!(
                            matches!(value,Real(n) if n.is_nan())
                                || matches!(value, Float(n) if n.is_nan())
                        );
                    }
                } else if errors {
                    assert_eq!(db.execute_one(&sql).unwrap_err(), "Division by zero");
                } else {
                    assert_eq!(row(&mut db, &sql), [Null]);
                }
            }
            for expr in ["power(0::float8,-2)", "pow(-0.0,-2)", "0::double ^ -1"] {
                let sql = format!("select {expr}");
                if ieee {
                    assert_eq!(row(&mut db, &sql), [Real(f64::INFINITY)]);
                } else {
                    assert_eq!(
                        db.execute_one(&sql).unwrap_err(),
                        "Out of Range Error: zero raised to a negative power is undefined"
                    );
                }
            }
            assert_eq!(
                row(
                    &mut db,
                    "select null/0,null//0,null%0,mod(null,0),0^null,pow(null,-2)"
                ),
                [Null, Null, Null, Null, Null, Null]
            );
            assert_eq!(
                row(&mut db, "select (-2147483648)%(-1),2^3^2,2*3^2,0^0"),
                [Int(0), Real(64.), Real(18.), Real(1.)]
            );
            assert!(
                db.execute_one("select (-2147483648)::int//(-1)::int")
                    .is_err()
            );
        }
    }
}

#[test]
fn scoped_assignments_and_resets() {
    for key in ["ieee_floating_point_ops", "error_on_division_by_zero"] {
        let mut db = Session::default();
        let mut other = db.connect();
        let sql = format!("select current_setting('{key}')");
        assert_eq!(row(&mut db, &sql), [Bool(true)]);
        db.execute(&format!("set global {key} to off; set session {key}='Yes'"))
            .unwrap();
        assert_eq!(row(&mut db, &sql), [Bool(true)]);
        assert_eq!(row(&mut other, &sql), [Bool(false)]);
        db.execute_one(&format!("reset session {key}")).unwrap();
        assert_eq!(row(&mut db, &sql), [Bool(false)]);
        db.execute_one(&format!("pragma {key}=null")).unwrap();
        assert_eq!(row(&mut db, &sql), [Null]);
        db.execute_one(&format!("set {key}=2")).unwrap();
        assert!(db.execute_one(&format!("set {key}='bad'")).is_err());
        assert_eq!(row(&mut db, &sql), [Bool(true)]);
        assert_eq!(row(&mut other, &sql), [Bool(false)]);
        db.execute_one(&format!("set {key}=default")).unwrap();
        assert_eq!(row(&mut db, &sql), [Bool(false)]);
        other.execute_one(&format!("reset global {key}")).unwrap();
        assert_eq!(row(&mut db, &sql), [Bool(true)]);
    }
}

#[test]
fn statement_binding_and_columns() {
    let mut db = Session::default();
    db.execute(
        "prepare p as select 4/0; prepare typed as select $1::int/0;
        prepare dynamic as select current_setting('threads')/0,4/0;
        prepare late as select $1/0; prepare echo as select $1;
        set ieee_floating_point_ops=false; set error_on_division_by_zero=1=2;
        create table t(i int); insert into t values (1),(null),(2)",
    )
    .unwrap();
    assert_eq!(row(&mut db, "execute p"), [Real(f64::INFINITY)]);
    assert_eq!(row(&mut db, "execute dynamic"), [Null, Null]);
    assert_eq!(row(&mut db, "execute typed(1)"), [Real(f64::INFINITY)]);
    assert_eq!(row(&mut db, "execute late(1)"), [Null]);
    assert_eq!(row(&mut db, "execute echo(1/0)"), [Null]);
    assert_eq!(
        row(
            &mut db,
            "select count(i/(i-i)),count(i%0),count(i//0) from t"
        ),
        [BigInt(0), BigInt(0), BigInt(0)]
    );
    assert_eq!(
        row(&mut db, "select regexp_extract('ab','(a)',1%0)"),
        [Text(String::new())]
    );
    db.execute("reset error_on_division_by_zero").unwrap();
    assert!(db.execute_one("select i/(i-i) from t").is_err());
    db.execute("reset ieee_floating_point_ops").unwrap();
    assert_eq!(row(&mut db, "select 4/0"), [Real(f64::INFINITY)]);
}

#[test]
fn repeated_and_mismatched_parameters_rebind() {
    let mut db = Session::default();
    db.execute(
        "prepare p as select $1::int/0,$1::double/0;
                prepare d as select $1::int/0;
                set ieee_floating_point_ops=false; set error_on_division_by_zero=false",
    )
    .unwrap();
    assert_eq!(row(&mut db, "execute p(1)"), [Null, Null]);
    assert_eq!(row(&mut db, "execute d(1.5)"), [Null]);
    assert_eq!(row(&mut db, "execute d(1)"), [Real(f64::INFINITY)]);
}

#[test]
fn table_arithmetic_uses_current_settings_after_schema_change() {
    let mut db = Session::default();
    db.execute(
        "create table nums(i int); insert into nums values (1);
        prepare rem as select i%0 from nums; set ieee_floating_point_ops=false;
        set error_on_division_by_zero=false; alter table nums alter i type double",
    )
    .unwrap();
    assert_eq!(row(&mut db, "execute rem"), [Null]);
    db.execute_one("reset ieee_floating_point_ops").unwrap();
    assert!(matches!(row(&mut db,"execute rem")[0],Real(n) if n.is_nan()));
}

#[test]
fn invalid_static_group_still_rejects_batch_before_writes() {
    let mut db = Session::default();
    db.execute_one("create table t(i int)").unwrap();
    assert!(
        db.execute("insert into t values (1); select regexp_extract('x','x',9+1)")
            .is_err()
    );
    assert_eq!(row(&mut db, "select count(*) from t"), [BigInt(0)]);
}

#[test]
fn prepared_insert_retains_policy_without_a_table_scan() {
    let mut db = Session::default();
    db.execute(
        "create table t(i double); prepare ins as insert into t values (4/0);
        set ieee_floating_point_ops=false; set error_on_division_by_zero=false;
        execute ins",
    )
    .unwrap();
    assert_eq!(row(&mut db, "select i from t"), [Real(f64::INFINITY)]);
}

#[test]
fn prepared_conflict_rebinds_but_returning_alone_keeps_policy() {
    let mut db = Session::default();
    db.execute(
        "create table t(id int primary key,i double); insert into t values (1,4);
        prepare up as insert into t values (1,3) on conflict do update set i=t.i/0;
        prepare ins as insert into t values (2,4) returning i/0;
        set ieee_floating_point_ops=false; set error_on_division_by_zero=false;
        execute up",
    )
    .unwrap();
    assert_eq!(row(&mut db, "select i from t"), [Null]);
    assert_eq!(row(&mut db, "execute ins"), [Real(f64::INFINITY)]);
}

#[test]
fn conditional_scalars_wait_for_statement_settings() {
    let mut db = Session::default();
    db.execute("set ieee_floating_point_ops=false; set error_on_division_by_zero=false")
        .unwrap();
    assert_eq!(
        row(
            &mut db,
            "select coalesce(1/0,42), case when (1/0) is null then (select 7) else 8 end"
        ),
        [Real(42.), Int(7)]
    );
}

#[test]
fn constant_arithmetic_prunes_unused_scalar_branches() {
    let mut db = Session::default();
    assert_eq!(row(&mut db, "select if(4/2=2,7,(select 1%0))"), [Int(7)]);
}

#[test]
fn integer_division_and_macro_divisors() {
    let mut db = Session::default();
    db.execute("set integer_division=true; set error_on_division_by_zero=false")
        .unwrap();
    assert_eq!(
        row(&mut db, "select 3/2,4/0,fdiv(4,0)"),
        [Int(1), Null, Real(f64::INFINITY)]
    );
    db.execute("set ieee_floating_point_ops=false").unwrap();
    assert_eq!(
        row(&mut db, "select fdiv(4,0),4/0,4//0"),
        [Null, Null, Null]
    );
    assert_eq!(row(&mut db, "select weighted_avg(1,0)"), [Null]);
    db.execute("reset error_on_division_by_zero").unwrap();
    assert_eq!(
        db.execute_one("select wavg(1,0)").unwrap_err(),
        "Division by zero"
    );
}

#[test]
fn prepared_csv_rebinds_arithmetic_with_the_scan() {
    let mut db = Session::with_csv_reader(|_| Ok("i\n4\n".to_owned()));
    db.execute(
        "prepare p as select i/0,4/0 from read_csv('test',header=true,columns={'i':'int'});
        set ieee_floating_point_ops=false; set error_on_division_by_zero=false",
    )
    .unwrap();
    assert_eq!(row(&mut db, "execute p"), [Null, Null]);
}

use pointer::Session;

fn rows(sql: &str) -> Vec<String> {
    Session::default()
        .execute_one(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| {
            row.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

#[test]
fn first_non_null_input_sets_each_group_limit() {
    assert_eq!(
        rows(
            "select g,min(v,n),max(v,n) from (values
            (1,null,0),(2,5,1),(1,2,2),(1,4,null),(1,0,0),(2,3,2),(3,null,null)
            ) t(g,v,n) group by g order by g"
        ),
        ["1|[0, 2]|[4, 2]", "2|[3]|[5]", "3|NULL|NULL"]
    );
    assert_eq!(
        rows("select min(x,0),max(x,null) from range(0) t(x)"),
        ["NULL|NULL"]
    );
    assert_eq!(
        rows("select min(x,0),max(x,null) from (values (null::int)) t(x)"),
        ["NULL|NULL"]
    );
}

#[test]
fn count_binding_and_runtime_validation() {
    assert_eq!(
        rows("select min(x,999999),max(x,'2') from range(4) t(x)"),
        ["[0, 1, 2, 3]|[3, 2]"]
    );
    for (count, reason) in [
        ("null", "cannot be NULL"),
        ("0", "must be > 0"),
        ("-1", "must be > 0"),
        ("1000000", "must be < 1000000"),
    ] {
        let error = Session::default()
            .execute_one(&format!("select max(42,{count})"))
            .unwrap_err();
        assert_eq!(
            error,
            format!("Invalid input for MIN/MAX: n value {reason}")
        );
    }
    for count in ["true", "1.5", "2::hugeint", "2::ubigint", "missing"] {
        assert!(
            Session::default()
                .execute_one(&format!("select min(x,{count}) from range(0) t(x)"))
                .is_err()
        );
    }
}

#[test]
fn duplicates_and_distinct_argument_pairs() {
    assert_eq!(
        rows(
            "select min(distinct x,3),max(x,4),min(x),max(x)
            from (values (2),(1),(2),(null),(4),(3)) t(x)"
        ),
        ["[1, 2, 3]|[4, 3, 2, 2]|1|4"]
    );
    assert_eq!(
        rows("select min(distinct x,n) from (values (1,3),(1,3),(1,4)) t(x,n)"),
        ["[1, 1]"]
    );
}

#[test]
fn typed_results_use_native_comparisons() {
    assert_eq!(
        rows(
            "select typeof(a),typeof(b),a,b from (select min(x::decimal(38,2),2) a,
            max(x::hugeint,2) b from range(5) t(x)) t"
        ),
        ["DECIMAL(38,2)[]|HUGEINT[]|[0.00, 1.00]|[4, 3]"]
    );
    assert_eq!(
        rows(
            "select max(x,2),min(x,2) from (values (interval 1 month),(interval 31 day),(null)) t(x)"
        ),
        ["[31 days, 1 month]|[1 month, 31 days]"]
    );
    assert_eq!(
        rows("select min(x,3),max(x,2) from (values ([1,null]),([1,2]),([1]),(null)) t(x)"),
        ["[[1], [1, 2], [1, NULL]]|[[1, NULL], [1, 2]]"]
    );
}

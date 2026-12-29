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

#[test]
fn ranked_capacity_uses_first_eligible_row_per_group() {
    assert_eq!(
        rows(
            "select g,arg_min(a,k,n),arg_max(a,k,n) from (values
            (1,null,0,0),(2,3,null,0),(3,4,2,1),(2,6,1,2),
            (2,7,0,null),(2,8,2,0),(3,9,0,3)) t(g,a,k,n) group by g order by g"
        ),
        ["1|NULL|NULL", "2|[7, 6]|[8, 6]", "3|[9]|[4]"]
    );
    assert_eq!(
        rows("select arg_min(i,i,0),arg_max(i,i,null) from range(0)t(i)"),
        ["NULL|NULL"]
    );
    assert_eq!(rows("select arg_min('a',1,999999)"), ["[a]"]);
    for (count, reason) in [
        ("null", "cannot be NULL"),
        ("0", "must be > 0"),
        ("-1", "must be > 0"),
        ("1000000", "must be < 1000000"),
    ] {
        let error = Session::default()
            .execute_one(&format!("select arg_max('x',1,{count})"))
            .unwrap_err();
        assert_eq!(
            error,
            format!("Invalid input for arg_min/arg_max: n value {reason}")
        );
    }
    for expr in ["arg_min(i,missing,2)", "arg_max(i,i,1.5)", "arg_min(i,i)"] {
        assert!(
            Session::default()
                .execute_one(&format!("select {expr} from range(0)t(i)"))
                .is_err()
        );
    }
}

#[test]
fn ranked_ties_and_distinct_triples() {
    assert_eq!(
        rows("select arg_min(i,1,4),arg_max(i,1,5) from range(8)t(i)"),
        ["[3, 1, 2, 0]|[3, 1, 4, 2, 0]"]
    );
    assert_eq!(
        rows(
            "select arg_min(i,k,3),arg_max(i,k,3)
        from (values (1,2),(2,2),(3,1),(4,1),(5,0),(6,2)) t(i,k)"
        ),
        ["[5, 4, 3]|[6, 1, 2]"]
    );
    assert_eq!(
        rows(
            "select arg_min(distinct a,k,n)
        from (values (1,2,5),(1,2,5),(1,3,5),(1,3,6),(2,4,5))t(a,k,n)"
        ),
        ["[1, 1, 1, 2]"]
    );
}

#[test]
fn ranked_payload_type_is_independent_of_full_width_unsigned_key() {
    assert_eq!(
        rows(
            "select typeof(a),a,b from (select arg_min(v,k,2) a,arg_max(v,k,2) b
        from (values (255::utinyint,'340282366920938463463374607431768211455'::uhugeint),
        (0::utinyint,'340282366920938463463374607431768211454'::uhugeint),
        (128::utinyint,0::uhugeint)) t(v,k)) u"
        ),
        ["UTINYINT[]|[128, 0]|[255, 0]"]
    );
    assert_eq!(
        rows("select arg_max(v,k,2) from (values (1.5::double,1),('NaN'::double,2)) t(v,k)"),
        ["[nan, 1.5]"]
    );
}

#[test]
fn nulls_last_preserves_payloads_in_both_directions() {
    assert_eq!(
        rows(
            "select typeof(lo),lo,hi from (select arg_min_nulls_last(a,v,4) lo,
            arg_max_nulls_last(a,v,4) hi from (values (null::uinteger,2147483648::uinteger),
            (10::uinteger,0::uinteger),(20::uinteger,4294967295::uinteger),
            (30::uinteger,null::uinteger)) t(a,v)) q"
        ),
        ["UINTEGER[]|[10, NULL, 20, 30]|[20, NULL, 10, 30]"]
    );
    assert_eq!(
        rows(
            "select arg_min_nulls_last(a,v,4),arg_max_nulls_last(a,v,4)
            from (values (null::hugeint,0::ubigint),(1::hugeint,18446744073709551615::ubigint),
            (-1::hugeint,9223372036854775808::ubigint),(2::hugeint,null::ubigint)) t(a,v)"
        ),
        ["[NULL, -1, 1, 2]|[1, -1, NULL, 2]"]
    );
}

#[test]
fn nulls_last_uses_first_row_capacity_even_for_nulls() {
    assert_eq!(
        rows(
            "select g,arg_min_nulls_last(a,k,n),arg_max_nulls_last(a,k,n) from (values
            (1,null,null,2),(2,null,0,1),(3,7,null,2),(1,2,1,0),(1,3,2,null),
            (1,4,3,3),(2,5,1,2),(3,8,null,1))t(g,a,k,n) group by g order by g"
        ),
        ["1|[2, 3]|[4, 3]", "2|[NULL]|[5]", "3|[8, 7]|[8, 7]"]
    );
    assert_eq!(
        rows("select arg_min_nulls_last(i,i,0),arg_max_nulls_last(i,i,null) from range(0)t(i)"),
        ["NULL|NULL"]
    );
    for n in ["null", "0", "-1", "1000000"] {
        assert!(
            Session::default()
                .execute_one(&format!("select arg_max_nulls_last(null,null,{n})"))
                .unwrap_err()
                .contains("n value")
        );
    }
}

#[test]
fn nulls_last_heap_ties_and_distinct_null_triples() {
    assert_eq!(
        rows("select arg_min_nulls_last(i,null,4),arg_max_nulls_last(i,null,5) from range(8)t(i)"),
        ["[3, 1, 2, 0]|[3, 1, 4, 2, 0]"]
    );
    assert_eq!(
        rows(
            "select arg_min_nulls_last(distinct a,k,5),arg_max_nulls_last(distinct a,k,5)
            from (values (null,1),(null,1),(3,null),(3,null),(1,0)) t(a,k)"
        ),
        ["[1, NULL, 3]|[NULL, 1, 3]"]
    );
}

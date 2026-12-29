use pointer::{Session, Value::*};

#[test]
fn greedy_tail_and_running_measures_reset_by_partition() {
    let out = Session::default()
        .execute_one(
            "select p,i,a_i,b_i,n,m,c,e from
         (values (1,3,2),(1,1,1),(1,2,2),(1,4,NULL),(1,5,1),(1,6,2),(2,1,1),(2,2,2)) t(p,i,v)
         match_recognize(partition by p order by i
         measures A.i as a_i,B.i as b_i,count(*) as n,match_number() as m,
         classifier() as c,final last(i) as e all rows per match
         pattern (A B+) define A as v=1,B as v>last(A.v)) order by p,i",
        )
        .unwrap();
    let row = |p, i, a, b, n, m, c: &str, e| {
        vec![
            Int(p),
            Int(i),
            Int(a),
            b,
            BigInt(n),
            UBigInt(m),
            Text(c.into()),
            Int(e),
        ]
    };
    assert_eq!(
        out.rows,
        [
            row(1, 1, 1, Null, 1, 1, "A", 3),
            row(1, 2, 1, Int(2), 2, 1, "B", 3),
            row(1, 3, 1, Int(3), 3, 1, "B", 3),
            row(1, 5, 5, Null, 1, 2, "A", 6),
            row(1, 6, 5, Int(6), 2, 2, "B", 6),
            row(2, 1, 1, Null, 1, 1, "A", 2),
            row(2, 2, 1, Int(2), 2, 1, "B", 2),
        ]
    );
}

#[test]
fn physical_navigation_and_nonoverlap() {
    let out = Session::default()
        .execute_one(
            "select * from (values (5),(3),(1),(4),(2)) t(i)
        match_recognize(order by i measures first(i) as f,i as l pattern(A A)
        define A as i>prev(i)) order by f",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![Int(2), Int(3)], vec![Int(4), Int(5)]]);
}

#[test]
fn reject_unsupported_patterns_even_without_rows() {
    for clause in [
        "pattern(A**)",
        "pattern(((A{64}){64})+)",
        "pattern(A{999999999})",
        "pattern(A|)",
        "pattern(A{3,2})",
        "after match skip to next row pattern(A)",
        "pattern(A{0,1025})",
    ] {
        let err = Session::default().execute_one(&format!(
            "from range(0) t(i) match_recognize(order by i measures i as x {clause} define A as true)"
        )).unwrap_err();
        assert!(
            err.to_string().contains("unsupported MATCH_RECOGNIZE"),
            "{clause}: {err}"
        );
    }
    for (size, reason) in [(32769, "bounded"), (32768, "cell limit")] {
        let err = Session::default()
            .execute_one(&format!(
                "from range({size}) t(i)
            match_recognize(order by i measures i as a,i as b,i as c,i as d,i as e,
            i as f,i as g,i as h,i as j pattern(A+) define A as true)"
            ))
            .unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
    }
}

#[test]
fn bounded_match_crosses_vectors_and_restarts_after_failed_start() {
    let out = Session::default()
        .execute_one(
            "from range(32768) t(i) match_recognize(order by i
        measures first(i) as f, last(i) as l, count(*) as n
        pattern(A B+) define A as next(i)>i, B as i>=2048 and i>first(A.i))",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(2047), BigInt(32767), BigInt(30721)]]);
}

#[test]
fn enforce_width_and_condition_caps_before_matching() {
    let measures = (0..17)
        .map(|i| format!("i as m{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let tests = ["i>0"; 9].join(" and ");
    let columns = (0..65)
        .map(|i| format!("i as c{i}"))
        .collect::<Vec<_>>()
        .join(",");
    for (query, reason) in [
        (
            format!(
                "from range(0) t(i) match_recognize(order by i measures {measures} pattern(A) define A as true)"
            ),
            "measure limit",
        ),
        (
            format!(
                "from range(0) t(i) match_recognize(order by i measures i as x pattern(A) define A as {tests})"
            ),
            "condition limit",
        ),
        (
            format!(
                "from (select {columns} from range(0) t(i)) match_recognize(order by c0 measures c0 as x pattern(A) define A as true)"
            ),
            "bounded",
        ),
    ] {
        let err = Session::default().execute_one(&query).unwrap_err();
        assert!(err.to_string().contains(reason), "{err}");
    }
}

#[test]
fn case_insensitive_variables() {
    let out = Session::default().execute_one("from range(2) t(i) match_recognize(order by i measures A.i as x,classifier() as c pattern(A B) define a as true,b as i>last(A.i))").unwrap();
    assert_eq!(out.rows, [vec![BigInt(0), Text("b".into())]]);
}

#[test]
fn measure_and_input_names() {
    let out = Session::default().execute_one("from (values(1,5,9)) t(i,n,n_1) match_recognize(order by i measures count(*) as n all rows per match pattern(A) define A as true)").unwrap();
    assert_eq!(out.rows, [vec![Int(1), BigInt(1), Int(5), Int(9)]]);
    assert_eq!(out.names, ["i", "n", "n_1", "n_1_1"]);
}

#[test]
fn shared_key() {
    let out = Session::default().execute_one("from range(1) t(i) match_recognize(partition by i order by i measures count(*) as n all rows per match pattern(A) define A as true)").unwrap();
    assert_eq!(out.rows, [vec![BigInt(0), BigInt(1)]]);
}

#[test]
fn final_as_identifier() {
    let out = Session::default().execute_one("from (values(1,9)) t(i,final) match_recognize(order by i measures final as x, final.i as y pattern(final) define final as true)").unwrap();
    assert_eq!(out.rows, [vec![Int(9), Int(1)]]);
}

#[test]
fn anchors_use_sorted_text_partitions_and_nulls_do_not_match() {
    let out = Session::default()
        .execute_one(
            "select * from (values ('a',2,'a'),('A',1,'a'),('a',1,'b'),
        (NULL,2,'a'),(NULL,1,NULL),('z',1,'A')) t(p,i,v)
        match_recognize(partition by p order by i measures first(i) as f,
        last(v) as l,count(*) as n,match_number() as m
        pattern(A+ $) define A as v='a') order by p",
        )
        .unwrap();
    let row = |p, i| vec![p, Int(i), Text("a".into()), BigInt(1), UBigInt(1)];
    assert_eq!(
        out.rows,
        [
            row(Text("A".into()), 1),
            row(Text("a".into()), 2),
            row(Null, 2)
        ]
    );
}

#[test]
fn zero_width_boundaries_and_exact_repetition() {
    let run = |pattern| {
        Session::default()
            .execute_one(&format!(
                "from (values (1,'b'),(2,'a'),(3,'a')) t(i,v)
         match_recognize(order by i measures first(i) as f,count(*) as n
         pattern {pattern})"
            ))
            .unwrap()
            .rows
    };
    assert!(run("($)").is_empty());
    assert!(run("(^ A+) define A as v='a'").is_empty());
    assert!(run("(^ A{2} $) define A as true").is_empty());
    assert_eq!(run("(A{2} $) define A as true"), [vec![Int(2), BigInt(2)]]);
    assert_eq!(run("(^ A{2}) define A as true"), [vec![Int(1), BigInt(2)]]);
    assert_eq!(
        run("(^ A B+ $) define A as v>next(v), B as v<first(A.v)"),
        [vec![Int(1), BigInt(3)]]
    );
}

#[test]
fn failed_greedy_suffix_can_restart_on_the_failed_row() {
    let out = Session::default()
        .execute_one(
            "from range(32768) t(i) match_recognize(order by i measures first(i) as f,
        count(*) as n pattern(A B+ $) define A as true,B as i<>32765)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(32765), BigInt(3)]]);
}

#[test]
fn bounded_text_and_repetition_guards() {
    for clause in [
        "pattern(A{0}) define A as true",
        "pattern(A{65}) define A as true",
        "pattern(A{,}) define A as true",
        "pattern(A B+ $) define A as true,B as i>first(A.i)",
        "pattern(A) define A as i='a'",
    ] {
        assert!(
            Session::default()
                .execute_one(&format!(
                    "from range(0) t(i) match_recognize(order by i measures count(*) as n {clause})"
                ))
                .is_err(),
            "{clause}"
        );
    }
    for size in [64, 65] {
        let out = Session::default().execute_one(&format!(
            "from (values('{}')) t(v) match_recognize(order by v measures first(v) as f pattern(A) define A as true)",
            "a".repeat(size)
        ));
        assert_eq!(out.is_ok(), size == 64);
    }
}

#[test]
fn end_only_pattern_has_no_scoped_measure_variables() {
    let err = Session::default()
        .execute_one("from range(1) t(i) match_recognize(order by i measures A.i as x pattern($))")
        .unwrap_err();
    assert!(
        err.to_string().contains("unknown pattern variable"),
        "{err}"
    );
}

#[test]
fn ordered_choices_restore_classifiers_and_scoped_values() {
    let run = |pattern| {
        Session::default()
            .execute_one(&format!(
                "from range(3) t(i) match_recognize(order by i
        measures classifier() as c,A.i as a,B.i as b all rows per match
        pattern({pattern}) define A as A.i>=0,B as true)"
            ))
            .unwrap()
            .rows
    };
    let a = |i| vec![BigInt(i), Text("A".into()), BigInt(i), Null];
    let b = |i, last_a| vec![BigInt(i), Text("B".into()), BigInt(last_a), BigInt(i)];
    assert_eq!(run("A | A B"), [a(0), a(1), a(2)]);
    assert_eq!(run("A+ B+"), [a(0), a(1), b(2, 1)]);
    assert_eq!(run("A+? B+"), [a(0), b(1, 0), b(2, 0)]);
    assert_eq!(run("^ (A A A | A) B{2,} $"), [a(0), b(1, 0), b(2, 0)]);
}

#[test]
fn empty_matches_keep_source_rows_and_advance_once() {
    let out = Session::default()
        .execute_one(
            "from (values(1,4),(2,5),(3,6)) t(i,v) match_recognize(order by i
         measures match_number() as m,count(*) as n,classifier() as c,
         first(i) as f,final last(i) as l,A.i as a all rows per match
         pattern((A*)*) define A as i=2)",
        )
        .unwrap();
    assert_eq!(
        out.rows,
        [
            vec![
                Int(1),
                UBigInt(1),
                BigInt(0),
                Null,
                Null,
                Null,
                Null,
                Int(4)
            ],
            vec![
                Int(2),
                UBigInt(2),
                BigInt(1),
                Text("A".into()),
                Int(2),
                Int(2),
                Int(2),
                Int(5)
            ],
            vec![
                Int(3),
                UBigInt(3),
                BigInt(0),
                Null,
                Null,
                Null,
                Null,
                Int(6)
            ],
        ]
    );
    let empty = Session::default()
        .execute_one(
            "from range(3) t(i) match_recognize(order by i measures count(*) as n pattern(()))",
        )
        .unwrap();
    assert_eq!(empty.rows, vec![vec![BigInt(0)]; 3]);
}

#[test]
fn nested_failure_and_optional_prefix_are_bounded() {
    for pattern in ["(A+)+ B", "(A*)* B", "(A*?)*? B", "(A | A A)* B"] {
        let out = Session::default()
            .execute_one(&format!(
                "from range(32768) t(i) match_recognize(order by i measures count(*) as n
             pattern({pattern}) define A as true,B as B.i=32768)"
            ))
            .unwrap();
        assert!(out.rows.is_empty());
    }
    let out = Session::default()
        .execute_one(
            "from range(50) t(i) match_recognize(order by i measures count(*) as n
         pattern((A{0,1}){50} A{50}) define A as true)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(50)]]);
}

#[test]
fn lookahead_is_not_reused_for_a_new_match_number() {
    let out = Session::default()
        .execute_one(
            "from range(3) t(i) match_recognize(order by i measures count(*) as n
         pattern(A* B | C) define A as true,B as match_number()=2,C as true)",
        )
        .unwrap();
    assert_eq!(out.rows, [vec![BigInt(1)], vec![BigInt(2)]]);
}

#[test]
fn reject_capture_dependent_branches_and_unbounded_expansion() {
    for clause in [
        "pattern((A|B) C) define A as true,B as true,C as i>first(B.i)",
        "pattern(A+ B) define A as true,B as i>last(A.i)",
        "pattern(A B) define A as true,B as A.i<i",
        "pattern(((()){64}){64})",
        "pattern()",
    ] {
        assert!(
            Session::default()
                .execute_one(&format!(
                    "from range(0) t(i) match_recognize(order by i measures count(*) as n {clause})"
                ))
                .is_err(),
            "{clause}"
        );
    }
}

#[test]
fn mandatory_empty_iterations_do_not_block_the_greedy_loop() {
    for pattern in ["(() | A)*", "(() | A)+", "(() | A){2,}", "(A??)+"] {
        let out = Session::default()
            .execute_one(&format!(
                "from range(3) t(i) match_recognize(order by i measures count(*) as n
             pattern({pattern}) define A as true)"
            ))
            .unwrap();
        assert_eq!(out.rows, [vec![BigInt(3)]], "{pattern}");
    }
}

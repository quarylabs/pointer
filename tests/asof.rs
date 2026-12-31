use pointer::{Session, Value::*};

#[test]
fn nearest_key_in_both_directions_and_operand_orders() {
    for (condition, expected) in [
        ("l.x >= r.y", 5),
        ("r.y < l.x", 4),
        ("l.x <= r.y", 5),
        ("r.y > l.x", 6),
        ("l.x > r.y", 4),
        ("l.x < r.y", 6),
        ("r.y >= l.x + 1", 6),
        ("r.y + 1 <= l.x", 4),
        ("l.x + (select 1) >= r.y", 6),
    ] {
        let sql = format!(
            "select r.y from (values (5)) l(x)
            asof inner join (values (7),(4),(6),(5),(1),(9),(null)) r(y) on {condition}"
        );
        assert_eq!(
            Session::default().execute_one(&sql).unwrap().rows,
            [vec![Int(expected)]],
            "{condition}"
        );
    }
}

#[test]
fn qualify_before_ranking_and_pad_only_unmatched_left_rows() {
    let mut db = Session::default();
    db.execute(
        "create table probes(id int, t int, k int);
        insert into probes values (1,6,1),(2,5,2),(3,null,1),(4,6,1),(5,6,null);
        create table quotes(t int, k int, price int, active boolean);
        insert into quotes values (5,1,9,true),(4,1,3,false),(3,1,2,true),
            (3,1,1,true),(6,2,1,true),(6,null,1,true),(2,1,1,true)",
    )
    .unwrap();
    let sql = "select id, price from probes asof left outer join quotes
        on id < 4 and probes.k = quotes.k and probes.t >= quotes.t
        and active and price + id < 10 order by 1";
    assert_eq!(
        db.execute_one(sql).unwrap().rows,
        [
            vec![Int(1), Int(2)],
            vec![Int(2), Null],
            vec![Int(3), Null],
            vec![Int(4), Null],
            vec![Int(5), Null]
        ]
    );
    assert_eq!(
        db.execute_one(&sql.replace("left outer ", ""))
            .unwrap()
            .rows,
        [vec![Int(1), Int(2)]]
    );
    assert!(
        db.execute_one(&sql.replace("order by", "where price = 1 order by"))
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn empty_inputs_and_false_conditions() {
    for (l, r, kind, predicate, padded) in [
        (1, 0, "left", "true", true),
        (0, 1, "left", "true", false),
        (1, 0, "inner", "true", false),
        (1, 1, "left", "false", true),
        (1, 1, "inner", "null", false),
    ] {
        let sql = format!(
            "select * from (select 1 as x limit {l}) l
            asof {kind} join (select 1 as y limit {r}) r on x >= y and {predicate}"
        );
        let result = Session::default().execute_one(&sql).unwrap();
        assert_eq!(
            result.rows,
            if padded {
                vec![vec![Int(1), Null]]
            } else {
                vec![]
            }
        );
    }
}

#[test]
fn earlier_false_conjunct_skips_failing_key() {
    let result = Session::default()
        .execute_one(
            "select y from (values (1)) l(x) asof left join (values ('bad')) r(y)
            on false and x >= cast(y as int)",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Null]]);
}

#[test]
fn duplicate_probes_survive_chained_joins() {
    let sql = "select * from (values (3),(3)) l(x)
        asof join (values (2),(1)) r(y) on x > y
        asof left join (values (3),(5)) s(z) on y < z";
    assert_eq!(
        Session::default().execute_one(sql).unwrap().rows,
        vec![vec![Int(3), Int(2), Int(3)]; 2]
    );
}

#[test]
fn conditional_keys_after_full_join_using() {
    let sql = "select k, y from (values (3)) l(k) full join (values (7)) m(k) using (k)
        asof left join (values (2),(6),(8)) r(y)
        on case when k in (3, 7) then k else 0 end >= coalesce(y, 0) order by k";
    assert_eq!(
        Session::default().execute_one(sql).unwrap().rows,
        [vec![Int(3), Int(2)], vec![Int(7), Int(6)]]
    );
}

#[test]
fn existence_checks_residuals_even_when_the_nearest_row_fails() {
    for (kind, expected) in [
        ("semi", vec![vec![Int(5), Int(1)]; 2]),
        (
            "anti",
            vec![
                vec![Int(3), Int(1)],
                vec![Int(5), Int(2)],
                vec![Null, Int(1)],
            ],
        ),
    ] {
        let sql = format!(
            "select * from (values (5,1),(5,1),(3,1),(5,2),(null,1)) l(x,k)
             asof {kind} join (values (5,1,0),(4,1,5),(4,1,6),(3,1,null),
                                      (null,2,9),(6,2,9)) r(y,g,v)
             on k=g and y<=x and x+v>8 order by 1,2"
        );
        let result = Session::default().execute_one(&sql).unwrap();
        assert_eq!(result.names, ["x", "k"]);
        assert_eq!(result.rows, expected);
    }
}

#[test]
fn existence_binds_both_inputs_but_exposes_only_the_left() {
    for kind in ["semi", "anti"] {
        let sql = format!(
            "select * from (select 1 as x) l
             asof {kind} join (select 1 as y limit 0) r on x > y"
        );
        let mut db = Session::default();
        let result = db.execute_one(&sql).unwrap();
        assert_eq!(result.names, ["x"]);
        assert_eq!(result.rows, vec![vec![Int(1)]; usize::from(kind == "anti")]);
        assert!(db.execute_one(&sql.replace('*', "r.y")).is_err());
        for invalid in ["x = y", "x > y and x < y", "x > y and missing"] {
            assert!(db.execute_one(&sql.replace("x > y", invalid)).is_err());
        }
    }
}

#[test]
fn hidden_right_alias_can_be_reused_for_a_qualified_star() {
    for (kind, y) in [("semi", 1), ("anti", 3)] {
        let sql = format!(
            "select r.* from (values (2)) l(x)
             asof {kind} join (values ({y})) r(y) on x > y
             cross join (values (4)) r(z)"
        );
        let result = Session::default().execute_one(&sql).unwrap();
        assert_eq!(result.names, ["z"]);
        assert_eq!(result.rows, [vec![Int(4)]]);
    }
}

#[test]
fn require_one_cross_input_ordering_even_without_rows() {
    for condition in ["x = y", "x > 0 and y <= 1", "x + y < 1", "x > y and y < x"] {
        let sql = format!(
            "select * from (select 1 as x limit 0) l
            asof join (select 2 as y) r on {condition}"
        );
        assert!(Session::default().execute_one(&sql).is_err(), "{condition}");
    }
}

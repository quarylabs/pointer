use pointer::{Session, Value::*};

#[test]
fn dependent_predicates_keep_each_right_position_once() {
    for (kind, expected) in [
        (
            "RIGHT_SEMI",
            vec![
                vec![Int(1), Int(5)],
                vec![Int(1), Int(5)],
                vec![Int(1), Int(6)],
            ],
        ),
        (
            "RIGHT_ANTI",
            vec![
                vec![Int(3), Int(7)],
                vec![Int(3), Int(7)],
                vec![Null, Int(9)],
            ],
        ),
    ] {
        let out = Session::default()
            .execute_one(&format!(
                "select r.* from (values (1),(1),(2)) l(a)
                 join by (type {kind}) (values (1,5),(1,5),(1,6),(3,7),(3,7),(null,9)) r(b,c)
                 on exists (select 1 where l.a = r.b) order by c"
            ))
            .unwrap();
        assert_eq!(out.names, ["b", "c"]);
        assert_eq!(out.rows, expected);
    }
}

#[test]
fn empty_left_still_binds_the_pair_and_keeps_the_right_using_key() {
    for (kind, count) in [("right_semi", 0), ("right_anti", 2)] {
        let from = format!("from range(0) l(k) join by (type {kind}) (values (1),(1)) r(k)");
        let mut session = Session::default();
        let out = session
            .execute_one(&format!("select * {from} using(k)"))
            .unwrap();
        assert_eq!(out.names, ["k"]);
        assert_eq!(out.rows, vec![vec![Int(1)]; count]);
        for sql in [
            format!("select * {from} on exists (select 1 where l.missing = r.k)"),
            format!("select * {from} on exists (select 1 where k = 1)"),
            format!("select l.* {from} on l.k = r.k"),
        ] {
            assert!(session.execute_one(&sql).is_err(), "{sql}");
        }
    }
}

#[test]
fn later_joins_can_reuse_a_discarded_qualifier() {
    let out = Session::default()
        .execute_one(
            "select l.* from (values (1)) l(a)
             join by (type right_semi) (values (1)) r(b) on l.a=r.b
             join (values (1)) l(c) on r.b=l.c",
        )
        .unwrap();
    assert_eq!(out.names, ["c"]);
    assert_eq!(out.rows, [vec![Int(1)]]);
}

use pointer::{Session, Value};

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
fn zip_restarts_per_filtered_input_and_pads_both_sides() {
    assert_eq!(
        rows(
            "select unnest(a), id + 1, unnest(b), unnest(null) from
            (values (0,[9],[9]), (1,[1,null,3],[4]), (2,[],[5,6]),
                    (3,null,[]), (4,[7],null)) t(id,a,b) where id > 0"
        ),
        [
            "1|2|4|NULL",
            "NULL|2|NULL|NULL",
            "3|2|NULL|NULL",
            "NULL|3|5|NULL",
            "NULL|3|6|NULL",
            "7|5|NULL|NULL"
        ]
    );
    assert!(rows("select 1, unnest([]), unnest(null::int[])").is_empty());
    assert_eq!(rows("select unnest([null])"), ["NULL"]);
}

#[test]
fn expansion_precedes_order_and_limit_and_preserves_nested_children() {
    assert_eq!(
        rows(
            "select unnest(xs) as x from (values (2,[1]), (1,[4,2,3])) t(id,xs)
              order by id,x limit 2"
        ),
        ["2", "3"]
    );
    assert_eq!(
        rows("select *, unnest(xs) from (select [[1,2],null,[]] as xs) t"),
        [
            "[[1, 2], NULL, []]|[1, 2]",
            "[[1, 2], NULL, []]|NULL",
            "[[1, 2], NULL, []]|[]"
        ]
    );
    assert_eq!(
        rows("select unnest(xs) from (select list(range) as xs from range(3)) t"),
        ["0", "1", "2"]
    );
}

#[test]
fn table_sources_expand_independently_and_bind_left_columns() {
    assert_eq!(
        rows(
            "select id, u.* from (values (1)) a(id) full join (values (2)) b(id)
            using (id) cross join unnest([id+1]) u(x) order by id"
        ),
        ["1|2", "2|3"]
    );
    assert_eq!(
        rows(
            "select t.id, u.x, v.y from (values (1,[2,null]),(2,[]),(3,null)) t(id,xs),
              unnest(t.xs) as u(x), unnest([10,20]) as v(y)"
        ),
        ["1|2|10", "1|2|20", "1|NULL|10", "1|NULL|20"]
    );
    assert_eq!(
        rows(
            "select count(*), count(x), sum(x) from range(3) t(i)
              cross join unnest([i,null]) u(x)"
        ),
        ["6|3|3"]
    );
    assert_eq!(
        rows("select unnest from unnest([2,1]::int array) order by 1"),
        ["1", "2"]
    );
    assert!(rows("select * from unnest(null)").is_empty());
}

#[test]
fn cross_join_chains_can_reference_earlier_comma_sources() {
    assert_eq!(
        rows(
            "select x, y from (select [1,2] as xs) t,
              unnest(xs) u(x) cross join unnest([x, x+1]) v(y)"
        ),
        ["1|1", "1|2", "2|2", "2|3"]
    );
    assert_eq!(
        rows(
            "select x from (select 3 as i) t, range(2) r(j)
              cross join unnest([i+j]) u(x)"
        ),
        ["3", "4"]
    );
}

#[test]
fn table_filter_and_timestamp_alias_survive_binding() {
    assert_eq!(
        rows("select x from unnest([1,2,null]) t(x) where x > 1"),
        ["2"]
    );
    let mut session = Session::default();
    session
        .execute_one("create table stamps as select unnest([]::timestamp[]) as EventTime")
        .unwrap();
    let description = session.execute_one("describe stamps").unwrap();
    assert_eq!(description.rows[0][0].to_string(), "EventTime");
    assert_eq!(description.rows[0][1].to_string(), "TIMESTAMP");
}

#[test]
fn child_type_survives_empty_materialization() {
    let mut session = Session::default();
    session
        .execute(
            "create table a as select unnest([]::bigint[]) as x;
                     create table b as select * from unnest(null::bigint[]) t(x);
                     insert into a values (42); insert into b values (42)",
        )
        .unwrap();
    for name in ["a", "b"] {
        let out = session
            .execute_one(&format!("select x from {name}"))
            .unwrap();
        assert_eq!(out.rows, [vec![Value::BigInt(42)]]);
    }
}

#[test]
fn computed_lists_are_bounded_before_evaluating_more_arguments() {
    let lists = "unnest([repeat('x', 1048576)]), ".repeat(33);
    let sql = format!("select {lists}unnest([cast('bad' as int)])");
    assert_eq!(
        Session::default().execute_one(&sql).unwrap_err(),
        "list materialization limit"
    );
}

#[test]
fn rejects_invalid_calls_even_without_rows() {
    for sql in [
        "select unnest(1) from range(0)",
        "select * from unnest('not a list')",
        "select unnest([1],[2])",
        "select * from unnest([1]) u(x,y)",
        "select 1 where unnest([true])",
        "select unnest([1]), count(*)",
        "select unnest(missing) from range(0)",
    ] {
        assert!(Session::default().execute_one(sql).is_err(), "{sql}");
    }
}

use pointer::{Session, Value::*};

#[test]
fn correlated_count_filters_bind_empty_inputs_and_preserve_duplicate_rows() {
    let mut db = Session::default();
    db.execute_one("create table item(m int)").unwrap();
    let filter = "select m from item o where (select count(*) as n from item
                  where (m=o.m and m=3) or (m=o.m and m=3))";
    assert!(db.execute_one(filter).unwrap().rows.is_empty());
    assert!(
        db.execute_one("select m from item o where (select count(*) from item where m=o.missing)")
            .is_err()
    );
    db.execute_one("insert into item values (3),(3),(4),(null)")
        .unwrap();
    for suffix in ["", " > 0", " = 2"] {
        let rows = db.execute_one(&format!("{filter}{suffix}")).unwrap().rows;
        assert_eq!(rows, [vec![Int(3)], vec![Int(3)]]);
    }
}

#[test]
fn scalar_count_starts_at_zero_and_limits_the_aggregate_row() {
    let rows = Session::default()
        .execute_one(
            "select o.k,
         (select count(*) from (values (1,1),(1,null),(2,null)) i(k,v) where i.k=o.k limit 1),
         (select count(v) from (values (1,1),(1,null),(2,null)) i(k,v) where i.k=o.k),
         (select count(*) from (values (1)) i(k) where i.k=o.k limit 0),
         (select count(*) where false)
         from (values (1),(2),(3),(null)) o(k) order by 1",
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        [
            vec![Int(1), BigInt(2), BigInt(1), Null, BigInt(0)],
            vec![Int(2), BigInt(1), BigInt(0), Null, BigInt(0)],
            vec![Int(3), BigInt(0), BigInt(0), Null, BigInt(0)],
            vec![Null, BigInt(0), BigInt(0), Null, BigInt(0)],
        ]
    );
}

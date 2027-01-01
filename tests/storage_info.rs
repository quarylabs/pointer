use pointer::{Session, Value::*};

#[test]
fn live_column_extents_share_the_row_vector() {
    let mut db = Session::default();
    db.execute("CREATE TABLE Items(Id BIGINT, label VARCHAR)")
        .unwrap();
    let query = "SELECT s.* FROM pragma_storage_info('main.ITEMS') AS s ORDER BY column_id";
    let empty = db.execute_one(query).unwrap();
    assert!(empty.rows.is_empty());
    assert_eq!(
        empty.names,
        [
            "row_group_id",
            "column_name",
            "column_id",
            "column_path",
            "segment_id",
            "segment_type",
            "start",
            "count",
            "compression",
            "stats",
            "has_updates",
            "persistent",
            "block_id",
            "block_offset",
            "additional_block_ids",
        ]
    );
    db.execute("INSERT INTO Items VALUES (1, NULL); INSERT INTO Items VALUES (2, 'x'), (3, NULL)")
        .unwrap();
    let extent = |index, name: &str, ty: &str| {
        vec![
            BigInt(0),
            Text(name.into()),
            BigInt(index),
            Text(format!("[{index}]")),
            BigInt(0),
            Text(ty.into()),
            BigInt(0),
            BigInt(3),
            Text("Uncompressed".into()),
            Null,
            Bool(false),
            Bool(false),
            Null,
            Null,
            Null,
        ]
    };
    assert_eq!(
        db.execute_one(query).unwrap().rows,
        [extent(0, "Id", "BIGINT"), extent(1, "label", "VARCHAR")]
    );
    assert_eq!(
        db.execute_one("SELECT count(distinct row_group_id) FROM pragma_storage_info('items')")
            .unwrap()
            .rows,
        [vec![BigInt(1)]]
    );
}

#[test]
fn cte_shadowing_does_not_replace_physical_storage() {
    let mut db = Session::default();
    db.execute("CREATE TABLE t AS SELECT * FROM range(5)")
        .unwrap();
    let result = db
        .execute_one(
            "WITH t AS (SELECT 7 AS n)
         SELECT t.n, s.count FROM t, pragma_storage_info('t') s
         WHERE s.segment_type = 'BIGINT'",
        )
        .unwrap();
    assert_eq!(result.rows, [vec![Int(7), BigInt(5)]]);
}

#[test]
fn storage_info_tracks_the_visible_table() {
    let mut db = Session::default();
    let query = "SELECT count FROM pragma_storage_info('t')";
    assert!(db.execute_one(query).is_err());
    db.execute("CREATE TABLE t AS SELECT * FROM range(5); BEGIN; DELETE FROM t WHERE range < 3")
        .unwrap();
    assert_eq!(db.execute_one(query).unwrap().rows, [vec![BigInt(2)]]);
    db.execute("ROLLBACK").unwrap();
    assert_eq!(db.execute_one(query).unwrap().rows, [vec![BigInt(5)]]);
    for args in ["", "NULL", "'t', 't'", "'other.t'"] {
        assert!(
            db.execute_one(&format!("FROM pragma_storage_info({args})"))
                .is_err()
        );
    }
}

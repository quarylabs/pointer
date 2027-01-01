use crate::{Expr, Result, Row};

/// Maximum input cardinality of one native scan vector, before selection.
pub const STANDARD_VECTOR_SIZE: usize = 2048;

// A selection vector borrows the matching lanes, including their original NULLs.
// Finish the successful prefix before reporting a predicate error: an earlier
// projection or aggregate may itself fail.
pub(super) fn scan(
    rows: &[Row],
    filter: Option<&Expr>,
    mut consume: impl FnMut(&[&Row]) -> Result<()>,
) -> Result<()> {
    let mut selected = Vec::new();
    selected
        .try_reserve_exact(STANDARD_VECTOR_SIZE.min(rows.len()))
        .map_err(|_| projection_error())?;
    for batch in rows.chunks(STANDARD_VECTOR_SIZE) {
        selected.clear();
        let result = batch.iter().try_for_each(|row| -> Result<()> {
            if let Some(predicate) = filter
                && !predicate.matches_filter(row, true)?
            {
                return Ok(());
            }
            selected.push(row);
            Ok(())
        });
        consume(&selected)?;
        result?;
    }
    Ok(())
}

pub(super) fn projection_error() -> String {
    "not enough memory for projection".into()
}

pub(super) fn project_row(
    exprs: &[Expr],
    required: Option<&[bool]>,
    row: &[crate::Value],
    oom: &mut dyn FnMut() -> String,
) -> Result<Row> {
    let mut values = Vec::new();
    values.try_reserve_exact(exprs.len()).map_err(|_| oom())?;
    for (i, expr) in exprs.iter().enumerate() {
        values.push(if required.is_some_and(|keep| !keep[i]) {
            crate::Value::Null
        } else {
            expr.eval_with_oom(row, oom)?
        });
    }
    Ok(values)
}

// Gather one column across all selected lanes at a time. Computed expressions
// retain the scalar evaluator's row order and diagnostics.
pub(super) fn project_batch(
    selected: &[&Row],
    slots: Option<&[usize]>,
    output: &mut [Row],
    exprs: &[Expr],
    required: Option<&[bool]>,
    error: &mut String,
) -> Result<()> {
    // The caller reserves the diagnostic before any rows are materialized.
    let mut oom = || std::mem::take(error);
    if let Some(slots) = slots
        && required.is_none()
    {
        for row in output.iter_mut() {
            row.try_reserve_exact(slots.len()).map_err(|_| oom())?;
        }
        for &slot in slots {
            for (row, source) in output.iter_mut().zip(selected) {
                row.push(source[slot].clone());
            }
        }
    } else {
        for (row, source) in output.iter_mut().zip(selected) {
            *row = project_row(exprs, required, source, &mut oom)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Session, Value};

    #[test]
    fn cardinality_and_lane_order() {
        for (n, expected) in [
            (0, vec![]),
            (1, vec![1]),
            (2047, vec![2047]),
            (2048, vec![2048]),
            (2049, vec![2048, 1]),
            (4096, vec![2048, 2048]),
            (4099, vec![2048, 2048, 3]),
        ] {
            let rows = vec![vec![]; n];
            let mut sizes = vec![];
            let mut offset = 0;
            scan(&rows, None, |batch| {
                sizes.push(batch.len());
                for row in batch {
                    assert!(std::ptr::eq(*row, &rows[offset]));
                    offset += 1;
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(sizes, expected);
            assert_eq!(offset, n);
        }
    }

    #[test]
    fn table_selection_projection_and_reduction_cross_vectors() {
        let mut db = Session::default();
        db.execute(
            "create table t as select i, i + 1 as j from range(4099) r(i);
            update t set j = null where i = 2048;
            update t set j = null where i = 4098",
        )
        .unwrap();
        let query = |sql: &str| db.connect().execute_one(sql).unwrap().rows;
        assert_eq!(
            query("select j,i,j from t where i >= 2047 and i < 2050"),
            vec![
                vec![
                    Value::BigInt(2048),
                    Value::BigInt(2047),
                    Value::BigInt(2048)
                ],
                vec![Value::Null, Value::BigInt(2048), Value::Null],
                vec![
                    Value::BigInt(2050),
                    Value::BigInt(2049),
                    Value::BigInt(2050)
                ]
            ]
        );
        assert_eq!(
            query("select i + 1 from t where j is null"),
            vec![vec![Value::BigInt(2049)], vec![Value::BigInt(4099)]]
        );
        assert_eq!(
            query("select count(*),count(j) from t where i >= 2047"),
            vec![vec![Value::BigInt(2052), Value::BigInt(2050)]]
        );
        assert_eq!(
            query("select count(distinct i % 2048) from t where i < 3 or i >= 4096"),
            vec![vec![Value::BigInt(3)]]
        );
        assert!(query("select i from t where i < 0").is_empty());
        assert_eq!(
            query("select exists(select i, cast('bad' as int) from t where i > 2047 order by 1)"),
            vec![vec![Value::Bool(true)]]
        );
    }

    #[test]
    fn parallel_scans_compact_selections_in_input_order() {
        let mut db = Session::default();
        db.execute("set threads=2; create table t as select i from range(32771) r(i)")
            .unwrap();
        let result = db
            .execute_one("select i from t where i % 2048 = 0")
            .unwrap();
        let expected: Vec<Row> = (0..=16).map(|i| vec![Value::BigInt(i * 2048)]).collect();
        assert_eq!(result.rows, expected);
    }
}

use super::{Arc, Result, StoredTable, Type, Value};
use crate::Row;
use crate::query::compact::Batch;

// Bound the logical append, including variable-width payloads. Physical
// allocations (including a private base on copy-on-write) can still fail.
const MAX_COPY_BYTES: usize = 128 * 1024 * 1024;

impl StoredTable {
    pub(in crate::query) fn can_copy_rows(&self) -> Result<bool> {
        if !self.can_buffer_append()
            || !self.dense()
            || (self.batch.is_some() && !self.repeated())
            || !self.table.types.iter().all(|ty| {
                matches!(
                    ty,
                    Type::Bool | Type::Int | Type::BigInt | Type::Text | Type::Double
                )
            })
        {
            return Ok(false);
        }
        let rows = &self.table.data.rows;
        let width = size_of::<Row>() + self.table.types.len() * size_of::<Value>();
        if self.len() > MAX_COPY_BYTES / width {
            return Err("cross product limit".into());
        }
        if self.table.types.contains(&Type::Text) {
            let mut remaining = MAX_COPY_BYTES / (self.len() / rows.len()) - rows.len() * width;
            for row in rows {
                for value in row {
                    if let Value::Text(text) = value {
                        if text.len() > remaining {
                            return Err("cross product limit".into());
                        }
                        remaining -= text.len();
                    }
                }
            }
        }
        Ok(true)
    }

    pub(in crate::query) fn double_rows(target: &mut Arc<Self>) -> Result<()> {
        let count = target.len();
        if Arc::get_mut(target).is_none() {
            // Copy only the physical period, not the logical repetitions.
            // page uses fallible row and string allocations unlike Arc::make_mut.
            let mut table = target.page(0, target.table.data.rows.len())?;
            table.data.names.clone_from(&target.column_names);
            let defaults = target
                .defaults
                .iter()
                .cloned()
                .zip(target.default_sql.iter().cloned())
                .collect();
            let mut next = Self::new(target.display_name.clone(), table, defaults);
            next.schema = target.schema.clone();
            *target = Arc::new(next);
        }
        let table = Arc::get_mut(target).unwrap();
        let len = 2 * count - table.table.data.rows.len();
        table.batch = Some(Arc::new(Batch::Repeat { len }));
        table.next_id = (2 * count) as u64;
        Ok(())
    }
}

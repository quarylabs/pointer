use super::{Catalog, Expr, Output, Parser, Result, Table, Type, Value};

use std::sync::{Arc, OnceLock};

#[derive(Clone)]
pub(crate) struct StoredTable {
    schema: Arc<()>,
    // Kept in row order. IDs survive deletes; revisions catch even same-value writes.
    versions: OnceLock<Vec<(u64, u64)>>,
    next_id: u64,
    pub(super) table: Table,
    pub(super) defaults: Vec<Value>,
}

pub(crate) enum Mutation {
    Update(Vec<(String, Expr)>, Option<Expr>),
    Delete(Option<Expr>),
    DropTable {
        if_exists: bool,
    },
    RenameTable(String),
    RenameColumn(String, String),
    Add {
        column: String,
        ty: Type,
        default: Option<Expr>,
        if_missing: bool,
    },
    DropColumn(String),
    ChangeType(String, Type, Option<Expr>),
    Default(String, Option<Expr>),
}

impl Parser {
    pub(super) fn column_default(&mut self) -> Result<Option<Expr>> {
        self.keyword("default").then(|| self.expr(0, 0)).transpose()
    }

    pub(super) fn alter(&mut self) -> Result<Mutation> {
        if self.keyword("rename") {
            if self.keyword("to") {
                return Ok(Mutation::RenameTable(self.ident()?));
            }
            self.keyword("column");
            let old = self.ident()?;
            self.require("to")?;
            return Ok(Mutation::RenameColumn(old, self.ident()?));
        }
        if self.keyword("add") {
            self.keyword("column");
            let if_missing = self.keyword("if");
            if if_missing {
                self.require("not")?;
                self.require("exists")?;
            }
            return Ok(Mutation::Add {
                column: self.ident()?,
                ty: self.ty()?,
                default: self.column_default()?,
                if_missing,
            });
        }
        if self.keyword("drop") {
            self.keyword("column");
            return Ok(Mutation::DropColumn(self.ident()?));
        }
        self.require("alter")?;
        self.keyword("column");
        let column = self.ident()?;
        if self.keyword("drop") {
            self.require("default")?;
            return Ok(Mutation::Default(column, None));
        }
        if self.keyword("set") {
            if let Some(expr) = self.column_default()? {
                return Ok(Mutation::Default(column, Some(expr)));
            }
            self.require("data")?;
        }
        self.require("type")?;
        let ty = self.ty()?;
        let using = self.keyword("using").then(|| self.expr(0, 0)).transpose()?;
        Ok(Mutation::ChangeType(column, ty, using))
    }
}

pub(super) fn default_value(expr: Option<Expr>, ty: Type) -> Result<Value> {
    match expr {
        Some(mut x) => {
            x.bind(&[])?;
            let value = x.eval(&[])?;
            // Validate now, but preserve the constant if the column later changes type.
            value.clone().cast(ty)?;
            Ok(value)
        }
        None => Ok(Value::Null),
    }
}

impl StoredTable {
    pub(super) fn new(table: Table, defaults: Vec<Value>) -> Self {
        let next_id = table.data.rows.len() as u64;
        Self {
            table,
            defaults,
            schema: Arc::new(()),
            versions: OnceLock::new(),
            next_id,
        }
    }

    // Until the first edit, row IDs are dense and all revisions are zero.
    fn versions(&self) -> &[(u64, u64)] {
        self.versions
            .get_or_init(|| (0..self.next_id).map(|id| (id, 0)).collect())
    }

    pub(super) fn rowid(&self, index: usize) -> Result<Value> {
        let id = self
            .versions
            .get()
            .map_or(index as u64, |rows| rows[index].0);
        Ok(Value::BigInt(id.try_into().map_err(|_| "rowid overflow")?))
    }

    fn input_row(&self, index: usize, with_id: bool) -> Result<std::borrow::Cow<'_, [Value]>> {
        let mut row = std::borrow::Cow::Borrowed(self.table.data.rows[index].as_slice());
        if with_id {
            row.to_mut().push(self.rowid(index)?);
        }
        Ok(row)
    }

    fn append(&mut self, rows: Vec<crate::Row>) {
        let end = self.next_id + rows.len() as u64;
        if let Some(versions) = self.versions.get_mut() {
            versions.extend((self.next_id..end).map(|id| (id, 0)));
        }
        self.next_id = end;
        self.table.data.rows.extend(rows);
    }

    // Copy-on-write can detach a table even when no rows match.
    pub(crate) fn unchanged_from(&self, base: &Self) -> bool {
        std::ptr::eq(self, base)
            || (Arc::ptr_eq(&self.schema, &base.schema)
                && self.next_id == base.next_id
                && (self.versions.get().is_none() && base.versions.get().is_none()
                    || self.versions() == base.versions()))
    }

    // Rebase local edits onto the latest committed rows, never rerunning predicates.
    pub(crate) fn merge(&mut self, base: &Self, local: &Self) -> Result<()> {
        if !Arc::ptr_eq(&self.schema, &base.schema) || !Arc::ptr_eq(&local.schema, &base.schema) {
            return Err("transaction conflict: schema changed".into());
        }
        let mut deleted = vec![];
        for &(id, revision) in base.versions() {
            let edit = local.versions().binary_search_by_key(&id, |v| v.0).ok();
            if edit.is_some_and(|i| local.versions()[i].1 == revision) {
                continue;
            }
            let index = self
                .versions()
                .binary_search_by_key(&id, |v| v.0)
                .ok()
                .filter(|&i| self.versions()[i].1 == revision)
                .ok_or("transaction conflict: row changed")?;
            if let Some(i) = edit {
                self.table.data.rows[index] = local.table.data.rows[i].clone();
                self.versions.get_mut().unwrap()[index] = local.versions()[i];
            } else {
                deleted.push(index);
            }
        }
        self.delete(deleted);
        // Both writers may have allocated the same private IDs.
        let first = local.versions().partition_point(|v| v.0 < base.next_id);
        // Keep private gaps unless a newer allocation forces IDs forward.
        self.versions();
        for &(id, revision) in &local.versions()[first..] {
            let id = id.max(self.next_id);
            self.versions.get_mut().unwrap().push((id, revision));
            self.next_id = id + 1;
        }
        self.next_id = self.next_id.max(local.next_id);
        self.table
            .data
            .rows
            .extend_from_slice(&local.table.data.rows[first..]);
        Ok(())
    }

    fn delete(&mut self, indices: Vec<usize>) {
        if indices.is_empty() {
            return;
        }
        self.versions();
        let retain = || {
            let mut deleted = indices.iter().copied().peekable();
            let mut index = 0;
            move || {
                let keep = deleted.next_if_eq(&index).is_none();
                index += 1;
                keep
            }
        };
        let mut keep = retain();
        self.table.data.rows.retain(|_| keep());
        let mut keep = retain();
        self.versions.get_mut().unwrap().retain(|_| keep());
    }

    fn slot(&self, column: &str) -> Result<usize> {
        self.table
            .data
            .names
            .iter()
            .position(|n| n == column)
            .ok_or_else(|| format!("unknown column {column}"))
    }

    pub(super) fn insert(&mut self, columns: Option<Vec<String>>, mut data: Output) -> Result<()> {
        if let Some(columns) = columns {
            if columns.len() != data.names.len() {
                return Err("wrong insert width".into());
            }
            let mut slots = vec![];
            for column in columns {
                let slot = self.slot(&column)?;
                if slots.contains(&slot) {
                    return Err(format!("duplicate column {column}"));
                }
                slots.push(slot);
            }
            for row in &mut data.rows {
                let values = std::mem::replace(row, self.defaults.clone());
                for (&slot, value) in slots.iter().zip(values) {
                    row[slot] = value;
                }
            }
        } else if self.table.types.len() != data.names.len() {
            return Err("wrong insert width".into());
        }
        Table::cast_rows(&self.table.types, &mut data.rows)?;
        self.append(data.rows);
        Ok(())
    }

    fn bindings(&self, name: &str) -> Vec<(Option<String>, String)> {
        self.table
            .data
            .names
            .iter()
            .map(|c| (Some(name.to_owned()), c.clone()))
            .collect()
    }

    fn bind_inputs<'a>(
        &self,
        name: &str,
        expressions: impl Iterator<Item = &'a mut Expr>,
    ) -> Result<bool> {
        let mut bindings = self.bindings(name);
        let mut with_id = false;
        for expr in expressions {
            if !with_id && expr.references_rowid() && !bindings.iter().any(|(_, n)| n == "rowid") {
                bindings.push((Some(name.to_owned()), "rowid".into()));
                with_id = true;
            }
            expr.bind(&bindings)?;
        }
        Ok(with_id)
    }

    fn matching_rows(&self, name: &str, mut filter: Option<Expr>) -> Result<Vec<usize>> {
        let rows = &self.table.data.rows;
        let Some(filter) = &mut filter else {
            return Ok((0..rows.len()).collect());
        };
        let with_id = self.bind_inputs(name, std::iter::once(&mut *filter))?;
        let mut indices = vec![];
        for i in 0..rows.len() {
            if filter.matches_filter(&self.input_row(i, with_id)?)? {
                indices.push(i);
            }
        }
        Ok(indices)
    }
}

impl Catalog {
    pub(super) fn mutate(&mut self, name: String, change: Mutation) -> Result<()> {
        let missing = || format!("unknown table {name}");
        if let Mutation::DropTable { if_exists } = change {
            if self.tables.remove(&name).is_none() && !if_exists {
                return Err(missing());
            }
            return Ok(());
        }
        if let Mutation::RenameTable(new) = change {
            if new != name && self.tables.contains_key(&new) {
                return Err(format!("table {new} already exists"));
            }
            let table = self.tables.remove(&name).ok_or_else(missing)?;
            self.tables.insert(new, table);
            return Ok(());
        }
        let stored = Arc::make_mut(self.tables.get_mut(&name).ok_or_else(missing)?);
        let ddl = !matches!(change, Mutation::Delete(_) | Mutation::Update(..));
        match change {
            Mutation::Delete(filter) => {
                stored.delete(stored.matching_rows(&name, filter)?);
            }
            Mutation::Update(assignments, filter) => {
                let mut updates = vec![];
                for (col, expr) in assignments {
                    let slot = stored.slot(&col)?;
                    if updates.iter().any(|(i, _)| *i == slot) {
                        return Err(format!("duplicate assignment to {col}"));
                    }
                    updates.push((slot, expr));
                }
                let with_id =
                    stored.bind_inputs(&name, updates.iter_mut().map(|(_, expr)| expr))?;
                let indices = stored.matching_rows(&name, filter)?;
                if !indices.is_empty() {
                    stored.versions();
                }
                // All expressions see the original row, even when swapping columns.
                let mut values = vec![];
                for &index in &indices {
                    let row = stored.input_row(index, with_id)?;
                    for (slot, expr) in &updates {
                        values.push(expr.eval(&row)?.cast(stored.table.types[*slot])?);
                    }
                }
                let rows = &mut stored.table.data.rows;
                let mut values = values.into_iter();
                for index in indices {
                    stored.versions.get_mut().unwrap()[index].1 += 1;
                    for (slot, _) in &updates {
                        rows[index][*slot] = values.next().unwrap();
                    }
                }
            }
            Mutation::RenameTable(_) | Mutation::DropTable { .. } => unreachable!(),
            Mutation::RenameColumn(old, new) => {
                let i = stored.slot(&old)?;
                if new != old && stored.table.data.names.contains(&new) {
                    return Err(format!("duplicate column {new}"));
                }
                stored.table.data.names[i] = new;
            }
            Mutation::Add {
                column,
                ty,
                default,
                if_missing,
            } => {
                if stored.table.data.names.contains(&column) {
                    if if_missing {
                        return Ok(());
                    }
                    return Err(format!("duplicate column {column}"));
                }
                let default = default_value(default, ty)?;
                let value = default.clone().cast(ty)?;
                for row in &mut stored.table.data.rows {
                    row.push(value.clone());
                }
                stored.table.data.names.push(column);
                stored.table.types.push(ty);
                stored.defaults.push(default);
            }
            Mutation::DropColumn(column) => {
                let i = stored.slot(&column)?;
                if stored.table.types.len() == 1 {
                    return Err("cannot drop last column".into());
                }
                stored.table.data.names.remove(i);
                stored.table.types.remove(i);
                stored.defaults.remove(i);
                for row in &mut stored.table.data.rows {
                    row.remove(i);
                }
            }
            Mutation::Default(column, expr) => {
                let i = stored.slot(&column)?;
                stored.defaults[i] = default_value(expr, stored.table.types[i])?;
            }
            Mutation::ChangeType(column, ty, using) => {
                let i = stored.slot(&column)?;
                stored.defaults[i].clone().cast(ty)?;
                let mut expr = using.unwrap_or(Expr::Slot(i));
                expr.bind(&stored.bindings(&name))?;
                let rows = &mut stored.table.data.rows;
                let values = rows
                    .iter()
                    .map(|row| expr.eval(row)?.cast(ty))
                    .collect::<Result<Vec<_>>>()?;
                for (row, value) in rows.iter_mut().zip(values) {
                    row[i] = value;
                }
                stored.table.types[i] = ty;
            }
        }
        if ddl {
            stored.schema = Arc::new(());
        }
        Ok(())
    }
}

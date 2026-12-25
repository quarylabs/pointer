use super::{Expr, Output, Parser, Result, Session, Table, Type, Value};

pub(crate) struct StoredTable {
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
            x.bind(&[], &[])?;
            x.eval(&[])?.cast(ty)
        }
        None => Ok(Value::Null),
    }
}

impl StoredTable {
    fn slot(&self, column: &str) -> Result<usize> {
        self.table
            .data
            .names
            .iter()
            .position(|n| n == column)
            .ok_or_else(|| format!("unknown column {column}").into())
    }

    pub(super) fn insert_slots(&self, columns: Option<Vec<String>>) -> Result<Option<Vec<usize>>> {
        let Some(columns) = columns else {
            return Ok(None);
        };
        let mut slots = Vec::with_capacity(columns.len());
        for column in columns {
            let slot = self.slot(&column)?;
            if slots.contains(&slot) {
                return Err(format!("duplicate column {column}").into());
            }
            slots.push(slot);
        }
        Ok(Some(slots))
    }

    pub(super) fn insert(&mut self, slots: Option<Vec<usize>>, mut data: Output) -> Result<()> {
        if let Some(slots) = slots {
            if slots.len() != data.names.len() {
                return Err("wrong insert width".into());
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
        self.table.data.rows.extend(data.rows);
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

    fn matching_rows(&self, name: &str, mut filter: Option<Expr>) -> Result<Vec<usize>> {
        let rows = &self.table.data.rows;
        let Some(filter) = &mut filter else {
            return Ok((0..rows.len()).collect());
        };
        filter.bind(&self.bindings(name), &self.table.types)?;
        let mut indices = vec![];
        for (i, row) in rows.iter().enumerate() {
            if filter.matches_filter(row, true)? {
                indices.push(i);
            }
        }
        Ok(indices)
    }
}

impl Session {
    pub(super) fn mutate(&mut self, name: String, change: Mutation) -> Result<()> {
        let missing = || format!("unknown table {name}");
        if let Mutation::DropTable { if_exists } = change {
            if self.tables.remove(&name).is_none() && !if_exists {
                return Err(missing().into());
            }
            return Ok(());
        }
        if let Mutation::RenameTable(new) = change {
            if new != name && self.tables.contains_key(&new) {
                return Err(format!("table {new} already exists").into());
            }
            let table = self.tables.remove(&name).ok_or_else(missing)?;
            self.tables.insert(new, table);
            return Ok(());
        }
        let stored = self.tables.get_mut(&name).ok_or_else(missing)?;
        match change {
            Mutation::Delete(filter) => {
                let mut deleted = stored.matching_rows(&name, filter)?.into_iter().peekable();
                let mut index = 0;
                stored.table.data.rows.retain(|_| {
                    let keep = deleted.next_if_eq(&index).is_none();
                    index += 1;
                    keep
                });
            }
            Mutation::Update(assignments, filter) => {
                let bindings = stored.bindings(&name);
                let mut updates = vec![];
                for (col, mut expr) in assignments {
                    let slot = stored.slot(&col)?;
                    if updates.iter().any(|(i, _)| *i == slot) {
                        return Err(format!("duplicate assignment to {col}").into());
                    }
                    expr.bind(&bindings, &stored.table.types)?;
                    updates.push((slot, expr));
                }
                let indices = stored.matching_rows(&name, filter)?;
                let rows = &mut stored.table.data.rows;
                // All expressions see the original row, even when swapping columns.
                let mut values = vec![];
                for &index in &indices {
                    for (slot, expr) in &updates {
                        values.push(
                            expr.eval(&rows[index])?
                                .cast(stored.table.types[*slot].clone())?,
                        );
                    }
                }
                let mut values = values.into_iter();
                for index in indices {
                    for (slot, _) in &updates {
                        rows[index][*slot] = values.next().unwrap();
                    }
                }
            }
            Mutation::RenameTable(_) | Mutation::DropTable { .. } => unreachable!(),
            Mutation::RenameColumn(old, new) => {
                let i = stored.slot(&old)?;
                if new != old && stored.table.data.names.contains(&new) {
                    return Err(format!("duplicate column {new}").into());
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
                    return Err(format!("duplicate column {column}").into());
                }
                let value = default_value(default, ty.clone())?;
                for row in &mut stored.table.data.rows {
                    row.push(value.clone());
                }
                stored.table.data.names.push(column);
                stored.table.types.push(ty);
                stored.defaults.push(value);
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
                stored.defaults[i] = default_value(expr, stored.table.types[i].clone())?;
            }
            Mutation::ChangeType(column, ty, using) => {
                let i = stored.slot(&column)?;
                let default = stored.defaults[i].clone().cast(ty.clone())?;
                let mut expr = using.unwrap_or(Expr::Slot(i));
                expr.bind(&stored.bindings(&name), &stored.table.types)?;
                let rows = &mut stored.table.data.rows;
                let values = rows
                    .iter()
                    .map(|row| expr.eval(row)?.cast(ty.clone()))
                    .collect::<Result<Vec<_>>>()?;
                for (row, value) in rows.iter_mut().zip(values) {
                    row[i] = value;
                }
                stored.table.types[i] = ty;
                stored.defaults[i] = default;
            }
        }
        Ok(())
    }
}

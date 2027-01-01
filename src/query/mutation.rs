mod conflict;
use super::constraint::{Constraint, Definition};
use super::{Catalog, Expr, Output, Parser, Result, Table, Token, Type, Value};
pub(crate) use conflict::ConflictClause;

mod index;
use std::sync::{Arc, OnceLock, Weak};

// Only the transaction's working catalog holds weak references. Dropping it
// on commit, rollback or disconnect releases every outstanding column update.
#[derive(Clone)]
pub(crate) struct PendingUpdates {
    first_private_id: u64,
    columns: Vec<Weak<()>>,
}

impl PendingUpdates {
    fn changed(old: &Value, new: &Value) -> bool {
        match (old, new) {
            (Value::Float(a), Value::Float(b)) => a != b && !(a.is_nan() && b.is_nan()),
            (Value::Real(a), Value::Real(b)) => a != b && !(a.is_nan() && b.is_nan()),
            _ => old != new,
        }
    }

    fn record(&mut self, table: &StoredTable, slot: usize) {
        let column = &table.column_updates[slot];
        if !self
            .columns
            .iter()
            .any(|entry| std::ptr::eq(entry.as_ptr(), Arc::as_ptr(column)))
        {
            self.columns.push(Arc::downgrade(column));
        }
    }
}

#[derive(Clone)]
pub(crate) struct StoredTable {
    indexes: Vec<index::Index>,
    index_schema: Arc<()>,
    column_updates: Vec<Arc<()>>,
    schema: Arc<()>,
    pub(super) batch: Option<Arc<super::compact::Batch>>,
    // Kept in row order. IDs survive deletes; revisions catch even same-value writes.
    versions: Arc<OnceLock<Vec<(u64, u64)>>>,
    next_id: u64,
    pub(super) table: Arc<Table>,
    pub(super) defaults: Vec<Value>,
    pub(super) constraints: Vec<Constraint>,
    pub(super) display_name: String,
    pub(super) column_names: Vec<String>,
    pub(super) default_sql: Vec<Option<String>>,
}

pub(crate) enum Returning {
    Star(Option<String>),
    Expression(Expr, Option<String>),
}

impl Parser {
    pub(super) fn returning(&mut self) -> Result<Vec<Returning>> {
        let mut items = vec![];
        if self.keyword("returning") {
            loop {
                items.push(if self.eat(Token::Mul) {
                    Returning::Star(None)
                } else if matches!(
                    self.tokens.as_slice(),
                    [Token::Word(_), Token::Period, Token::Mul, ..]
                ) {
                    let name = self.ident()?;
                    self.tokens.next();
                    self.tokens.next();
                    Returning::Star(Some(name))
                } else {
                    Returning::Expression(self.expr(0, 0)?, self.alias()?)
                });
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        Ok(items)
    }
}

pub(super) struct PreparedInsert {
    pub rows: Vec<crate::Row>,
    pub updates: std::collections::BTreeMap<usize, crate::Row>,
    pub output: Output,
}

struct Projection {
    exprs: Vec<Expr>,
    result: Output,
}

impl Projection {
    fn bind(table: &StoredTable, name: &str, items: Vec<Returning>) -> Result<Self> {
        let mut result = Output::default();
        let mut exprs = vec![];
        let mut bindings = None;
        for item in items {
            match item {
                Returning::Star(qualifier) => {
                    if qualifier.as_deref().is_some_and(|q| q != name) {
                        return Err("unknown table in RETURNING".into());
                    }
                    result.names.extend_from_slice(&table.column_names);
                    exprs.extend((0..table.table.types.len()).map(Expr::Slot));
                }
                Returning::Expression(mut expr, alias) => {
                    result.names.push(alias.unwrap_or_else(|| match &expr {
                        Expr::Column(_, n) => n.clone(),
                        _ => format!("expr{}", exprs.len()),
                    }));
                    expr.bind(
                        bindings.get_or_insert_with(|| table.bindings(name)),
                        &table.table.types,
                    )?;
                    exprs.push(expr);
                }
            }
        }

        Ok(Self { exprs, result })
    }

    fn set_count(&mut self, affected: usize) -> Result<()> {
        if !self.exprs.is_empty() {
            return Ok(());
        }
        let count = i64::try_from(affected).map_err(|_| "affected row count out of range")?;
        self.result.names.push("Count".into());
        self.result.rows.push(vec![Value::BigInt(count)]);
        Ok(())
    }

    fn push(&mut self, row: &[Value]) -> Result<()> {
        self.result.rows.push(
            self.exprs
                .iter()
                .map(|expr| expr.eval(row))
                .collect::<Result<_>>()?,
        );
        Ok(())
    }
}

pub(crate) enum Mutation {
    AddPrimary(Definition),
    Update {
        assignments: Vec<(String, Expr)>,
        alias: Option<String>,
        sources: Vec<super::FromItem>,
        filter: Option<Expr>,
        returning: Vec<Returning>,
    },
    Delete {
        alias: Option<String>,
        sources: Vec<super::FromItem>,
        filter: Option<Expr>,
        returning: Vec<Returning>,
    },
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
                return Ok(Mutation::RenameTable(self.declared_name()?));
            }
            self.keyword("column");
            let old = self.ident()?;
            self.require("to")?;
            return Ok(Mutation::RenameColumn(old, self.declared_name()?));
        }
        if self.keyword("add") {
            if let Some(key) = self.table_key()? {
                if !key.primary() {
                    return Err("only ADD PRIMARY KEY is supported".into());
                }
                return Ok(Mutation::AddPrimary(key));
            }
            self.keyword("column");
            let if_missing = self.keyword("if");
            if if_missing {
                self.require("not")?;
                self.require("exists")?;
            }
            return Ok(Mutation::Add {
                column: self.declared_name()?,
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

pub(super) fn default_value(expr: Option<Expr>, ty: Type) -> Result<(Value, Option<String>)> {
    match expr {
        Some(mut x) => {
            // Binding can fold away casts needed to replay the default.
            let sql = x.default_sql()?;
            x.bind(&[], &[])?;
            let value = x.eval(&[])?;
            // Validate now, but preserve the constant if the column later changes type.
            value.clone().cast(ty)?;
            Ok((value, Some(sql)))
        }
        None => Ok((Value::Null, None)),
    }
}

impl StoredTable {
    pub(super) fn new(
        display_name: String,
        mut table: Table,
        defaults: Vec<(Value, Option<String>)>,
    ) -> Self {
        let (defaults, default_sql) = defaults.into_iter().unzip();
        // Bindings use folded names; inspection preserves the spelling in the DDL.
        let column_names = table.data.names.clone();
        for name in &mut table.data.names {
            name.make_ascii_lowercase();
        }
        let next_id = table.data.rows.len() as u64;
        Self {
            display_name,
            column_names,
            default_sql,
            index_schema: Arc::new(()),
            column_updates: table.types.iter().map(|_| Arc::new(())).collect(),
            table: Arc::new(table),
            defaults,
            constraints: vec![],
            schema: Arc::new(()),
            versions: Default::default(),
            indexes: Default::default(),
            batch: None,
            next_id,
        }
    }

    pub(crate) fn pending_updates(&self) -> PendingUpdates {
        PendingUpdates {
            first_private_id: self.next_id,
            columns: vec![],
        }
    }

    fn indexed(&self, slot: usize) -> bool {
        self.indexes.iter().any(|i| i.slot == slot)
            || self.constraints.iter().any(|key| key.indexes(slot))
    }

    pub(super) fn dense(&self) -> bool {
        self.versions.get().is_none()
    }

    pub(super) fn install_batch(&mut self, batch: Arc<super::compact::Batch>) {
        // An older snapshot can still initialize its dense IDs at the old length.
        self.versions = Default::default();
        self.next_id += batch.len as u64;
        self.batch = Some(batch);
    }

    // Until the first edit, row IDs are dense and all revisions are zero.
    fn versions(&self) -> &[(u64, u64)] {
        self.versions
            .get_or_init(|| (0..self.next_id).map(|id| (id, 0)).collect())
    }

    fn reserve_append(&mut self, additional: usize) -> Result<()> {
        // Doubling a large table can exceed the address budget even when
        // the incoming batch fits. Keep amortized growth for small inserts.
        let stored = &mut Arc::make_mut(&mut self.table).data.rows;
        if !stored.is_empty() {
            if additional.saturating_mul(size_of::<crate::Row>()) >= 1024 * 1024 {
                stored.try_reserve_exact(additional)
            } else {
                stored
                    .try_reserve(additional)
                    .or_else(|_| stored.try_reserve_exact(additional))
            }
            .map_err(|_| "not enough memory for appended rows")?;
        }
        if let Some(versions) = Arc::make_mut(&mut self.versions).get_mut() {
            versions
                .try_reserve(additional)
                .map_err(|_| "not enough memory for row versions")?;
        }
        Ok(())
    }

    pub(super) fn append(&mut self, rows: Vec<crate::Row>) -> Result<()> {
        self.reserve_append(rows.len())?;
        let stored = &mut Arc::make_mut(&mut self.table).data.rows;
        let end = self.next_id + rows.len() as u64;
        for index in &mut self.indexes {
            index.extend(&rows, self.next_id..end);
        }
        if let Some(versions) = Arc::make_mut(&mut self.versions).get_mut() {
            versions.extend((self.next_id..end).map(|id| (id, 0)));
        }
        self.next_id = end;
        if stored.is_empty() {
            *stored = rows;
        } else {
            stored.extend(rows);
        }
        Ok(())
    }

    // Copy-on-write can detach a table even when no rows match.
    pub(crate) fn unchanged_from(&self, base: &Self) -> bool {
        std::ptr::eq(self, base)
            || (Arc::ptr_eq(&self.schema, &base.schema)
                && Arc::ptr_eq(&self.index_schema, &base.index_schema)
                && self.next_id == base.next_id
                && self.table.data.rows.len() == base.table.data.rows.len()
                && (self.versions.get().is_none() && base.versions.get().is_none()
                    || self.versions() == base.versions()))
    }

    // Rebase local edits onto the latest committed rows, never rerunning predicates.
    pub(crate) fn merge(&mut self, base: &Self, local: &Self) -> Result<()> {
        if !Arc::ptr_eq(&self.schema, &base.schema) || !Arc::ptr_eq(&local.schema, &base.schema) {
            return Err("transaction conflict: schema changed".into());
        }
        self.expand(0)?;
        if !Arc::ptr_eq(&local.index_schema, &base.index_schema) {
            if !Arc::ptr_eq(&self.index_schema, &base.index_schema) {
                return Err("transaction conflict: indexes changed".into());
            }
            self.index_schema = local.index_schema.clone();
            self.indexes = local.indexes.clone();
        }
        self.versions();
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
                Arc::make_mut(&mut self.table).data.rows[index] = local.table.data.rows[i].clone();
                Arc::make_mut(&mut self.versions).get_mut().unwrap()[index] = local.versions()[i];
            } else {
                deleted.push(index);
            }
        }
        if deleted.is_empty() {
            self.rebuild_indexes();
        } else {
            self.delete(deleted)?;
        }
        // Both writers may have allocated the same private IDs.
        let first = local.versions().partition_point(|v| v.0 < base.next_id);
        let rows = if local.batch.is_some() {
            local.page(first, local.len())?.data.rows
        } else {
            local.table.data.rows[first..].to_vec()
        };
        self.append(rows)?;
        // This is still the staged catalog: disjoint edits can collide on a key.
        for key in &self.constraints {
            key.check(self.table.data.rows.iter())?;
        }
        Ok(())
    }

    fn delete(&mut self, indices: Vec<usize>) -> Result<()> {
        if indices.is_empty() {
            return Ok(());
        }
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
        if let Some(versions) = Arc::make_mut(&mut self.versions).get_mut() {
            versions.retain(|_| keep());
        } else {
            // Until the first edit, original positions are IDs. Only allocate
            // versions for survivors, before removing any rows.
            let mut versions = Vec::new();
            versions
                .try_reserve_exact(self.table.data.rows.len() - indices.len())
                .map_err(|_| "not enough memory for row versions")?;
            versions.extend((0..self.next_id).filter(|_| keep()).map(|id| (id, 0)));
            self.versions = Arc::new(OnceLock::from(versions));
        }
        let mut keep = retain();
        Arc::make_mut(&mut self.table).data.rows.retain(|_| keep());
        self.rebuild_indexes();
        Ok(())
    }

    pub(super) fn add_constraint(&mut self, def: Definition) -> Result<()> {
        if def.primary() && self.constraints.iter().any(Constraint::primary) {
            return Err("multiple primary keys".into());
        }
        let key = def.bind(&self.table.data.names)?;
        key.check(self.table.data.rows.iter())?;
        self.constraints.push(key);
        Ok(())
    }

    fn slot(&self, column: &str) -> Result<usize> {
        self.table
            .data
            .names
            .iter()
            .position(|n| n == column)
            .ok_or_else(|| format!("unknown column {column}"))
    }

    pub(super) fn can_buffer_append(&self) -> bool {
        // Key checks and index probes need to see the appended rows.
        !self.table.data.rows.is_empty() && self.constraints.is_empty() && self.indexes.is_empty()
    }

    pub(super) fn prepare_insert(
        &self,
        name: &str,
        columns: Option<Vec<String>>,
        mut data: Output,
        conflict: Option<Box<ConflictClause>>,
        returning: Vec<Returning>,
    ) -> Result<PreparedInsert> {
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
        if let Some(clause) = conflict {
            if !clause.ignore_all_keys() {
                let projection = Projection::bind(self, name, returning)?;
                return self.upsert(name, *clause, data.rows, projection);
            }
            super::constraint::skip_conflicts(
                &self.constraints,
                &self.table.data.rows,
                &mut data.rows,
            )?;
        } else {
            for key in &self.constraints {
                key.check_insert(&self.table.data.rows, &data.rows)?;
            }
        }
        let mut projection = Projection::bind(self, name, returning)?;
        if !projection.exprs.is_empty() {
            for row in &data.rows {
                projection.push(row)?;
            }
        }
        projection.set_count(data.rows.len())?;
        Ok(PreparedInsert {
            rows: data.rows,
            updates: Default::default(),
            output: projection.result,
        })
    }

    pub(super) fn bindings(&self, name: &str) -> Vec<crate::Binding> {
        self.table
            .data
            .names
            .iter()
            .enumerate()
            .map(|(slot, c)| crate::Binding::new(Some(name.to_owned()), c.clone(), slot))
            .collect()
    }

    fn mutation_bindings(
        &self,
        target: &str,
        source: Option<&super::Input<'_>>,
    ) -> (Vec<crate::Binding>, Vec<Type>) {
        let mut bindings = self.bindings(target);
        let mut columns = self.table.types.clone();
        if let Some(input) = source {
            let width = bindings.len();
            bindings.extend(input.names.iter().cloned().map(|b| b.offset(width)));
            columns.extend_from_slice(&input.columns);
        }
        (bindings, columns)
    }

    fn matching_using(
        &self,
        target: &str,
        input: &super::Input<'_>,
        filter: Option<Expr>,
    ) -> Result<Vec<usize>> {
        let rows = &self.table.data.rows;
        let Some(mut filter) = filter else {
            return Ok(if input.rows.is_empty() {
                vec![]
            } else {
                (0..rows.len()).collect()
            });
        };
        let (bindings, columns) = self.mutation_bindings(target, Some(input));
        filter.bind(&bindings, &columns)?;

        // An integer equijoin needs only the distinct non-NULL source keys.
        let width = self.table.types.len();
        if let Expr::Binary(left, Token::Eq, right) = &filter
            && let (Expr::Slot(a), Expr::Slot(b)) = (&**left, &**right)
            && columns[*a].integer()
            && columns[*b].integer()
            && (*a < width) != (*b < width)
        {
            let (probe, build) = (*a.min(b), *a.max(b) - width);
            let keys: std::collections::HashSet<_> = input
                .rows
                .iter()
                .filter_map(|row| row[build].integer())
                .collect();
            return Ok(rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| row[probe].integer().filter(|v| keys.contains(v)).map(|_| i))
                .collect());
        }

        let (indices, _, _) = self.stage_from(&input.rows, Some(&filter), &[])?;
        Ok(indices)
    }

    fn stage_from(
        &self,
        source: &[crate::Row],
        filter: Option<&Expr>,
        updates: &[(usize, Expr)],
    ) -> Result<(Vec<usize>, Vec<Value>, usize)> {
        let mut matched = 0;
        let rows = &self.table.data.rows;
        let mut indices = vec![];
        let mut values = vec![];
        if rows.len().saturating_mul(source.len()) > super::MAX_PRODUCT_ROWS {
            return Err("cross product limit".into());
        }
        for (index, original) in rows.iter().enumerate() {
            let mut row = original.clone();
            let width = row.len();
            let start = values.len();
            let previous_matches = matched;
            for right in source {
                row.truncate(width);
                row.extend_from_slice(right);
                if let Some(expr) = filter
                    && !expr.matches_filter(&row, true)?
                {
                    continue;
                }
                // UPDATE counts pairs; DELETE counts distinct target indices.
                matched += 1;
                values.truncate(start);
                for (slot, expr) in updates {
                    let value = expr.eval(&row)?.cast(self.table.types[*slot])?;
                    if matches!(value, Value::Null)
                        && self.constraints.iter().any(|key| key.requires_value(*slot))
                    {
                        return Err("Constraint Error: NOT NULL constraint failed".into());
                    }
                    values.push(value);
                }
            }
            if matched != previous_matches {
                indices.push(index);
            }
        }
        Ok((indices, values, matched))
    }
    fn matching_rows(
        &self,
        name: &str,
        mut filter: Option<Expr>,
        tail: &[crate::Row],
    ) -> Result<Vec<usize>> {
        let rows = &self.table.data.rows;
        let Some(filter) = &mut filter else {
            return Ok((0..rows.len() + tail.len()).collect());
        };
        filter.bind(&self.bindings(name), &self.table.types)?;
        if let Some(indices) = self.lookup(filter) {
            return Ok(indices);
        }
        let mut indices = vec![];
        for (i, row) in rows.iter().chain(tail).enumerate() {
            if filter.matches_filter(row, true)? {
                indices.push(i);
            }
        }
        Ok(indices)
    }

    fn prepare_edit(&self, name: &str, change: Mutation, tail: &[crate::Row]) -> Result<Edit> {
        Ok(match change {
            Mutation::Delete { alias, filter, .. } => {
                Edit::Delete(self.matching_rows(alias.as_deref().unwrap_or(name), filter, tail)?)
            }
            Mutation::Update {
                assignments,
                alias,
                filter,
                ..
            } => {
                let name = alias.as_deref().unwrap_or(name);
                let bindings = self.bindings(name);
                let mut updates = vec![];
                for (col, mut expr) in assignments {
                    let slot = self.slot(&col)?;
                    if updates.iter().any(|(i, _)| *i == slot) {
                        return Err(format!("duplicate assignment to {col}"));
                    }
                    expr.bind(&bindings, &self.table.types)?;
                    updates.push((slot, expr));
                }

                let indices = self.matching_rows(name, filter, tail)?;
                let rows = &self.table.data.rows;
                let mut values = vec![];
                // Every assignment sees the original row, including in the append.
                for &index in &indices {
                    let row = rows.get(index).unwrap_or_else(|| &tail[index - rows.len()]);
                    for (slot, expr) in &updates {
                        values.push(expr.eval(row)?.cast(self.table.types[*slot])?);
                    }
                }
                Edit::Update {
                    indices,
                    slots: updates.into_iter().map(|(s, _)| s).collect(),
                    values,
                }
            }
            Mutation::DropColumn(column) => {
                let i = self.slot(&column)?;
                if self.table.types.len() == 1 {
                    return Err("cannot drop last column".into());
                }
                Edit::DropColumn(i)
            }
            _ => unreachable!(),
        })
    }

    fn apply_edit(&mut self, edit: Edit) -> Result<()> {
        match edit {
            Edit::Delete(indices) => self.delete(indices)?,
            Edit::Update {
                indices,
                slots,
                values,
            } => {
                if indices.is_empty() {
                    return Ok(());
                }
                self.versions();
                let versions = Arc::make_mut(&mut self.versions).get_mut().unwrap();
                let rows = &mut Arc::make_mut(&mut self.table).data.rows;
                let mut values = values.into_iter();
                for index in indices {
                    versions[index].1 += 1;
                    for &slot in &slots {
                        rows[index][slot] = values.next().unwrap();
                    }
                }
            }
            Edit::DropColumn(i) => {
                let table = Arc::make_mut(&mut self.table);
                table.data.names.remove(i);
                table.types.remove(i);
                self.column_updates.remove(i);
                self.defaults.remove(i);
                self.column_names.remove(i);
                self.default_sql.remove(i);
                for row in &mut table.data.rows {
                    row.remove(i);
                }
                self.schema = Arc::new(());
            }
        }
        Ok(())
    }
}

enum Edit {
    Delete(Vec<usize>),
    Update {
        indices: Vec<usize>,
        slots: Vec<usize>,
        values: Vec<Value>,
    },
    DropColumn(usize),
}

// One edit can use the two slices directly. A second requires the edited rows,
// so materialize before it, before other statements, or at commit.
// Predicates and casts are evaluated immediately, never replayed on flush.
pub(crate) struct PendingAppend {
    name: String,
    rows: Vec<crate::Row>,
    edit: Option<Edit>,
}

impl PendingAppend {
    pub(super) fn new(name: String, rows: Vec<crate::Row>) -> Self {
        Self {
            name,
            rows,
            edit: None,
        }
    }

    pub(super) fn accepts(&self, name: &str, change: &Mutation) -> bool {
        self.name == name
            && self.edit.is_none()
            && match change {
                Mutation::Update {
                    sources, returning, ..
                }
                | Mutation::Delete {
                    sources, returning, ..
                } => sources.is_empty() && returning.is_empty(),
                Mutation::DropColumn(_) => true,
                _ => false,
            }
    }

    pub(super) fn stage(&mut self, catalog: &mut Catalog, change: Mutation) -> Result<Output> {
        let table = &catalog.tables[&self.name];
        let edit = table.prepare_edit(&self.name, change, &self.rows)?;
        let mut projection = Projection::bind(table, &self.name, vec![])?;
        match &edit {
            Edit::Delete(indices) => projection.set_count(indices.len())?,
            Edit::Update {
                indices,
                slots,
                values,
            } => {
                projection.set_count(indices.len())?;
                if let Some(pending) = catalog.pending_updates.get_mut(&self.name) {
                    for (offset, &slot) in slots.iter().enumerate() {
                        if indices.iter().enumerate().any(|(i, &row)| {
                            row < table.table.data.rows.len()
                                && PendingUpdates::changed(
                                    &table.table.data.rows[row][slot],
                                    &values[i * slots.len() + offset],
                                )
                        }) {
                            pending.record(table, slot);
                        }
                    }
                }
            }
            Edit::DropColumn(_) => {}
        }
        self.edit = Some(edit);
        Ok(projection.result)
    }

    pub(crate) fn flush(self, catalog: &mut Catalog) -> Result<()> {
        let stored = Arc::make_mut(catalog.tables.get_mut(&self.name).unwrap());
        stored.append(self.rows)?;
        if let Some(edit) = self.edit {
            stored.apply_edit(edit)?;
        }
        Ok(())
    }
}

impl Catalog {
    pub(super) fn mutate(&mut self, name: String, mut change: Mutation) -> Result<Output> {
        let missing = || format!("unknown table {name}");
        if let Mutation::DropTable { if_exists } = change {
            if self.tables.remove(&name).is_none() && !if_exists {
                return Err(missing());
            }
            self.pending_updates.remove(&name);
            return Ok(Output::default());
        }
        if matches!(
            change,
            Mutation::RenameTable(_)
                | Mutation::RenameColumn(..)
                | Mutation::DropColumn(_)
                | Mutation::ChangeType(..)
                | Mutation::AddPrimary(_)
        ) && self
            .tables
            .get(&name)
            .is_some_and(|table| !table.indexes.is_empty())
        {
            return Err(format!(
                "Dependency Error: Cannot alter entry \"{name}\" because there are entries that depend on it."
            ));
        }
        if let Mutation::RenameTable(display_name) = change {
            let new = display_name.to_ascii_lowercase();
            if new != name && self.tables.contains_key(&new) {
                return Err(format!("table {new} already exists"));
            }
            let mut table = self.tables.remove(&name).ok_or_else(missing)?;
            let stored = Arc::make_mut(&mut table);
            stored.display_name = display_name;
            stored.schema = Arc::new(());
            if let Some(updates) = self.pending_updates.remove(&name) {
                self.pending_updates.insert(new.clone(), updates);
            }
            self.tables.insert(new, table);
            return Ok(Output::default());
        }
        // Finish scanning before borrowing the target for writes, including self joins.
        let source = match &mut change {
            Mutation::Update { sources, .. } | Mutation::Delete { sources, .. }
                if !sources.is_empty() =>
            {
                Some(
                    self.scan_sources(std::mem::take(sources), self)?
                        .into_owned(),
                )
            }
            _ => None,
        };
        let stored = Arc::make_mut(self.tables.get_mut(&name).ok_or_else(missing)?);
        let batch = stored.batch.clone();
        let base_len = stored.table.data.rows.len();
        stored.expand(0)?;
        Self::mutate_rows(
            stored,
            self.pending_updates.get_mut(&name),
            name,
            change,
            source,
        )
        .inspect_err(|_| {
            // Edit validation rolls back row changes. Restore the storage layout too.
            if batch.is_some() {
                Arc::make_mut(&mut stored.table)
                    .data
                    .rows
                    .truncate(base_len);
                stored.batch = batch;
            }
        })
    }

    fn mutate_rows(
        stored: &mut StoredTable,
        pending: Option<&mut PendingUpdates>,
        name: String,
        change: Mutation,
        source: Option<super::Input<'_>>,
    ) -> Result<Output> {
        match change {
            Mutation::AddPrimary(def) => stored.add_constraint(def)?,
            Mutation::Delete {
                alias,
                filter,
                returning,
                ..
            } => {
                let target = alias.as_deref().unwrap_or(&name);
                let mut projection = Projection::bind(stored, target, returning)?;
                let indices = match source {
                    Some(input) => stored.matching_using(target, &input, filter)?,
                    None => stored.matching_rows(target, filter, &[])?,
                };
                projection.set_count(indices.len())?;
                if !projection.exprs.is_empty() {
                    for &i in &indices {
                        projection.push(&stored.table.data.rows[i])?;
                    }
                }
                stored.delete(indices)?;
                return Ok(projection.result);
            }
            Mutation::Update {
                assignments,
                alias,
                mut filter,
                returning,
                ..
            } => {
                let target = alias.as_deref().unwrap_or(&name);
                let mut projection = Projection::bind(stored, target, returning)?;
                let (bindings, columns) = stored.mutation_bindings(target, source.as_ref());
                let mut updates = vec![];
                for (col, mut expr) in assignments {
                    let slot = stored.slot(&col)?;
                    if updates.iter().any(|(i, _)| *i == slot) {
                        return Err(format!("duplicate assignment to {col}"));
                    }
                    expr.bind(&bindings, &columns)?;
                    updates.push((slot, expr));
                }
                let (indices, mut values, matched) = if let Some(input) = source {
                    if let Some(expr) = &mut filter {
                        expr.bind(&bindings, &columns)?;
                    }
                    stored.stage_from(&input.rows, filter.as_ref(), &updates)?
                } else {
                    let indices = stored.matching_rows(target, filter, &[])?;
                    let mut values = vec![];
                    for &index in &indices {
                        let row = &stored.table.data.rows[index];
                        for (slot, expr) in &updates {
                            values.push(expr.eval(row)?.cast(stored.table.types[*slot])?);
                        }
                    }
                    let matched = indices.len();
                    (indices, values, matched)
                };
                projection.set_count(matched)?;
                if indices.is_empty() {
                    return Ok(projection.result);
                }
                stored.versions();
                let rows = &mut Arc::make_mut(&mut stored.table).data.rows;
                // Swap back on failure before changing any row revisions.
                let swap = |rows: &mut [crate::Row], values: &mut [Value]| {
                    let mut values = values.iter_mut();
                    for &index in &indices {
                        for (slot, _) in &updates {
                            std::mem::swap(&mut rows[index][*slot], values.next().unwrap());
                        }
                    }
                };
                swap(rows, &mut values);
                for key in &stored.constraints {
                    if !updates.iter().any(|(slot, _)| key.includes(*slot)) {
                        continue;
                    }
                    if let Err(err) = key.check(rows.iter()) {
                        swap(rows, &mut values);
                        return Err(err);
                    }
                }
                if !projection.exprs.is_empty() {
                    for &index in &indices {
                        if let Err(err) = projection.push(&rows[index]) {
                            swap(rows, &mut values);
                            return Err(err);
                        }
                    }
                }
                // Indexed updates are delete/insert operations in DuckDB, not
                // in-place changes that would block construction of an index.
                if let Some(pending) = pending
                    && !updates.iter().any(|(slot, _)| stored.indexed(*slot))
                {
                    for (offset, (slot, _)) in updates.iter().enumerate() {
                        if indices.iter().enumerate().any(|(i, &row)| {
                            stored.versions()[row].0 < pending.first_private_id
                                && PendingUpdates::changed(
                                    &stored.table.data.rows[row][*slot],
                                    &values[i * updates.len() + offset],
                                )
                        }) {
                            pending.record(stored, *slot);
                        }
                    }
                }
                let versions = Arc::make_mut(&mut stored.versions).get_mut().unwrap();
                for index in indices {
                    versions[index].1 += 1;
                }
                if updates
                    .iter()
                    .any(|(slot, _)| stored.indexes.iter().any(|index| index.slot == *slot))
                {
                    stored.rebuild_indexes();
                }
                return Ok(projection.result);
            }
            Mutation::RenameTable(_) | Mutation::DropTable { .. } => unreachable!(),
            Mutation::RenameColumn(old, display_name) => {
                let new = display_name.to_ascii_lowercase();
                let i = stored.slot(&old)?;
                if new != old && stored.table.data.names.contains(&new) {
                    return Err(format!("duplicate column {new}"));
                }
                stored.column_names[i] = display_name;
                Arc::make_mut(&mut stored.table).data.names[i] = new;
            }
            Mutation::Add {
                column,
                ty,
                default,
                if_missing,
            } => {
                let display_name = column;
                let column = display_name.to_ascii_lowercase();
                if stored.table.data.names.contains(&column) {
                    if if_missing {
                        return Ok(Output::default());
                    }
                    return Err(format!("duplicate column {column}"));
                }
                let (default, sql) = default_value(default, ty)?;
                let value = default.clone().cast(ty)?;
                let table = Arc::make_mut(&mut stored.table);
                for row in &mut table.data.rows {
                    row.push(value.clone());
                }
                table.data.names.push(column);
                table.types.push(ty);
                stored.column_updates.push(Arc::new(()));
                stored.defaults.push(default);
                stored.column_names.push(display_name);
                stored.default_sql.push(sql);
            }
            Mutation::DropColumn(column) => {
                let i = stored.slot(&column)?;
                if stored.table.types.len() == 1 {
                    return Err("cannot drop last column".into());
                }
                if stored.constraints.iter().any(|key| key.indexes(i)) {
                    return Err("cannot drop a key column".into());
                }
                stored.constraints.retain_mut(|key| key.drop_column(i));
                let table = Arc::make_mut(&mut stored.table);
                table.data.names.remove(i);
                table.types.remove(i);
                stored.column_updates.remove(i);
                stored.defaults.remove(i);
                stored.column_names.remove(i);
                stored.default_sql.remove(i);
                for row in &mut table.data.rows {
                    row.remove(i);
                }
            }
            Mutation::Default(column, expr) => {
                let i = stored.slot(&column)?;
                (stored.defaults[i], stored.default_sql[i]) =
                    default_value(expr, stored.table.types[i])?;
            }
            Mutation::ChangeType(column, ty, using) => {
                let i = stored.slot(&column)?;
                if stored.constraints.iter().any(|key| key.indexes(i)) {
                    return Err("cannot change type of a key column".into());
                }
                stored.defaults[i].clone().cast(ty)?;
                let mut expr = using.unwrap_or(Expr::Slot(i));
                expr.bind(&stored.bindings(&name), &stored.table.types)?;
                let table = Arc::make_mut(&mut stored.table);
                let rows = &mut table.data.rows;
                let mut values = Vec::new();
                values
                    .try_reserve_exact(rows.len())
                    .map_err(|_| "not enough memory for column conversion")?;
                for row in rows.iter() {
                    values.push(expr.eval(row)?.cast(ty)?);
                }
                if stored.constraints.iter().any(|key| key.requires_value(i))
                    && values.contains(&Value::Null)
                {
                    return Err("Constraint Error: NOT NULL constraint failed".into());
                }
                for (row, value) in rows.iter_mut().zip(values) {
                    row[i] = value;
                }
                table.types[i] = ty;
            }
        }
        stored.schema = Arc::new(());
        Ok(Output::default())
    }
}

#[cfg(test)]
mod delete_version_tests {
    use crate::Session;

    #[test]
    fn first_delete_allocates_only_survivors_and_keeps_id_gaps() {
        let mut db = Session::default();
        db.execute(
            "create table t(i int); insert into t values (0),(1),(2);
             begin; insert into t values (3),(4),(5);
             delete from t where i % 2 = 0; commit",
        )
        .unwrap();
        {
            let catalog = db.committed.lock().unwrap();
            let table = &catalog.tables["t"];
            let versions = table.versions.get().unwrap();
            assert_eq!(versions.capacity(), 3);
            assert_eq!(versions, &[(1, 0), (3, 0), (5, 0)]);
            assert_eq!(table.next_id, 6);
        }
        db.execute(
            "update t set i=i where i=3; begin;
             insert into t values (6),(7); delete from t where i=1 or i=7;
             commit; insert into t values (8)",
        )
        .unwrap();
        let catalog = db.committed.lock().unwrap();
        assert_eq!(
            catalog.tables["t"].versions(),
            &[(3, 1), (5, 0), (6, 0), (8, 0)]
        );
    }

    #[test]
    fn deleting_every_row_does_not_reuse_ids() {
        let mut db = Session::default();
        db.execute(
            "create table t(i int); insert into t values (0);
             begin; insert into t values (1); delete from t; commit",
        )
        .unwrap();
        assert_eq!(
            db.committed.lock().unwrap().tables["t"]
                .versions
                .get()
                .unwrap()
                .capacity(),
            0
        );
        db.execute_one("insert into t values (2)").unwrap();
        assert_eq!(
            db.committed.lock().unwrap().tables["t"].versions(),
            &[(2, 0)]
        );
    }

    #[test]
    fn staged_delete_conflicts_with_same_value_write_without_partial_publication() {
        let mut db = Session::default();
        db.execute("create table t(i int); insert into t values (0),(1)")
            .unwrap();
        let mut other = db.connect();
        db.execute(
            "begin; create table private_table(i int); insert into t values (2),(3);
             delete from t where i % 2 = 0",
        )
        .unwrap();
        other.execute_one("update t set i=i where i=0").unwrap();
        assert!(
            db.execute_one("commit")
                .unwrap_err()
                .contains("row changed")
        );
        let catalog = other.committed.lock().unwrap();
        assert!(!catalog.tables.contains_key("private_table"));
        assert_eq!(catalog.tables["t"].versions(), &[(0, 1), (1, 0)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_growth_and_failed_reservations_preserve_row_ids() {
        let mut db = crate::Session::default();
        db.execute("create table t(i int); insert into t values (42)")
            .unwrap();
        let mut catalog = db.committed.lock().unwrap();
        let table = Arc::make_mut(catalog.tables.get_mut("t").unwrap());
        assert_eq!(table.versions(), [(0, 0)]);
        assert!(table.reserve_append(usize::MAX).is_err());
        assert_eq!(table.table.data.rows, [[Value::Int(42)]]);
        assert_eq!(table.versions(), [(0, 0)]);
        assert_eq!(table.next_id, 1);

        for _ in 0..3 {
            table.append(vec![vec![Value::Int(7)]; 50_000]).unwrap();
        }
        let rows = &table.table.data.rows;
        assert_eq!(rows.len(), 150_001);
        assert!(rows.capacity() < 200_000);
        assert_eq!(table.versions().len(), rows.len());
        assert_eq!(table.versions().last(), Some(&(150_000, 0)));
    }
}

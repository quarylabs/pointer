use super::{Catalog, GroupKey, HashSet, Parser, Result, StoredTable, Token, Value};
use crate::Row;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Reference {
    columns: Vec<String>,
    parent: String,
    target: Option<Vec<String>>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct ForeignKey {
    reference: Reference,
    parent_id: u64,
}

impl Parser {
    pub(super) fn reference(&mut self, columns: Vec<String>) -> Result<Reference> {
        self.require("references")?;
        let parent = self.ident()?;
        let target = (self.peek() == &Token::LParen)
            .then(|| self.key_columns())
            .transpose()?;
        Ok(Reference {
            columns,
            parent,
            target,
        })
    }
}

fn slots(table: &StoredTable, names: &[String]) -> Result<Vec<usize>> {
    let mut slots = Vec::new();
    for name in names {
        let slot = table.slot(name)?;
        if slots.contains(&slot) {
            return Err(format!("invalid foreign key column {name}"));
        }
        slots.push(slot);
    }
    Ok(slots)
}

impl Reference {
    pub(super) fn bind(
        mut self,
        name: &str,
        child: &StoredTable,
        catalog: &Catalog,
    ) -> Result<ForeignKey> {
        let parent = if self.parent == name {
            child
        } else {
            catalog
                .tables
                .get(&self.parent)
                .ok_or("unknown referenced table")?
        };
        let (_, key) = self.resolve(child, parent)?;
        if self.target.is_none() {
            self.target = Some(
                key.iter()
                    .map(|&i| parent.table.data.names[i].clone())
                    .collect(),
            );
        }
        Ok(ForeignKey {
            reference: self,
            parent_id: parent.identity,
        })
    }

    // Resolve against current column order: dropping an unrelated column can move slots.
    fn resolve<'a>(
        &self,
        child: &StoredTable,
        parent: &'a StoredTable,
    ) -> Result<(Vec<usize>, &'a [usize])> {
        let columns = slots(child, &self.columns)?;
        let target = self
            .target
            .as_ref()
            .map(|names| slots(parent, names))
            .transpose()?;
        let key = parent
            .constraints
            .iter()
            .find(|key| key.matches_reference(target.as_deref()))
            .ok_or("foreign key requires a matching primary or unique key")?
            .columns();
        if columns.len() != key.len()
            || columns
                .iter()
                .zip(key)
                .any(|(&i, &j)| child.table.types[i] != parent.table.types[j])
        {
            return Err("foreign key column count or type mismatch".into());
        }
        Ok((columns, key))
    }
}

fn row_key(row: &Row, slots: &[usize]) -> Option<Vec<GroupKey>> {
    slots
        .iter()
        .map(|&i| (!matches!(row[i], Value::Null)).then(|| GroupKey::new(&row[i])))
        .collect()
}

fn check(
    child: &StoredTable,
    columns: &[usize],
    parent: &StoredTable,
    target: &[usize],
) -> Result<()> {
    let available: HashSet<_> = parent
        .table
        .data
        .rows
        .iter()
        .filter_map(|row| row_key(row, target))
        .collect();
    let same_table = std::ptr::eq(child, parent);
    if child.table.data.rows.iter().any(|row| {
        row_key(row, columns).is_some_and(|key| {
            !available.contains(&key) || (same_table && row_key(row, target).as_ref() == Some(&key))
        })
    }) {
        return Err("Constraint Error: Violates foreign key constraint".into());
    }
    Ok(())
}

impl Catalog {
    pub(super) fn referenced_by_other(&self, name: &str) -> bool {
        self.tables.iter().any(|(child, table)| {
            child != name
                && table
                    .foreign_keys
                    .iter()
                    .any(|key| key.reference.parent == name)
        })
    }

    pub(super) fn participates(&self, name: &str) -> bool {
        self.tables
            .get(name)
            .is_some_and(|table| !table.foreign_keys.is_empty())
            || self.referenced_by_other(name)
    }

    // A concurrent ALTER can reuse a referenced column name for a different
    // key. Require the new binding and parent schema to have coexisted.
    pub(crate) fn check_reference_schemas(&self, working: &Self, committed: &Self) -> Result<()> {
        for (name, child) in &self.tables {
            for key in &child.foreign_keys {
                let target = &key.reference.parent;
                let parent = self.tables.get(target).ok_or("referenced table dropped")?;
                if ![working, committed].iter().any(|source| {
                    source
                        .tables
                        .get(name)
                        .is_some_and(|t| t.identity == child.identity)
                        && source
                            .tables
                            .get(target)
                            .is_some_and(|t| t.same_schema(parent))
                }) {
                    return Err("transaction conflict: referenced schema changed".into());
                }
            }
        }
        Ok(())
    }

    pub(crate) fn check_references(
        &self,
        change: Option<(&str, &Catalog)>,
        base: Option<&Catalog>,
    ) -> Result<()> {
        for (name, child) in &self.tables {
            for key in &child.foreign_keys {
                let reference = &key.reference;
                if let Some((changed, _)) = change
                    && changed != name
                    && changed != reference.parent
                {
                    continue;
                }
                let parent = self
                    .tables
                    .get(&reference.parent)
                    .filter(|table| table.identity == key.parent_id)
                    .ok_or("Dependency Error: referenced table dropped or replaced")?;
                let (columns, target) = reference.resolve(child, parent)?;
                check(child, &columns, parent, target)?;
                // DuckDB keeps committed child keys visible until commit, even
                // after a local delete. Transaction-local inserts can be undone.
                if let Some(base) = base
                    && change.is_some_and(|(changed, _)| changed == reference.parent)
                    && let Some(original) =
                        base.tables.values().find(|t| t.identity == child.identity)
                    && !std::ptr::eq(original.as_ref(), child.as_ref())
                {
                    let (original_columns, _) = reference.resolve(original, parent)?;
                    check(original, &original_columns, parent, target)?;
                }
                // A self-reference cannot use a parent inserted by this statement
                // or remove a key that was referenced at statement start.
                if name == &reference.parent
                    && let Some((_, before)) = change
                {
                    let old = &before.tables[name];
                    let (old_columns, old_target) = reference.resolve(old, old)?;
                    check(child, &columns, old, old_target)?;
                    check(old, &old_columns, parent, target)?;
                }
            }
        }
        Ok(())
    }
}

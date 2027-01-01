use super::{Expr, Parser, PreparedInsert, Projection, Result, StoredTable};
use crate::{Row, Token};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) struct ConflictClause {
    target: Vec<String>,
    update: Option<ConflictUpdate>,
}

impl ConflictClause {
    pub(super) fn ignore_all_keys(&self) -> bool {
        self.target.is_empty() && self.update.is_none()
    }
}

struct ConflictUpdate {
    assignments: Vec<(String, Option<Expr>)>,
    filter: Option<Expr>,
}

impl Parser {
    pub(in crate::query) fn conflict_clause(&mut self) -> Result<Option<Box<ConflictClause>>> {
        if !self.keyword("on") {
            return Ok(None);
        }
        self.require("conflict")?;
        let mut target = vec![];
        if self.eat(Token::LParen) {
            loop {
                target.push(self.ident()?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        }
        if self.keyword("where") {
            return Err(
                "ON CONFLICT WHERE clause is only supported in DO UPDATE SET ... WHERE ...".into(),
            );
        }
        self.require("do")?;
        let update = if self.keyword("nothing") {
            None
        } else {
            self.require("update")?;
            self.require("set")?;
            let mut assignments = vec![];
            loop {
                let column = self.ident()?;
                self.expect(Token::Eq)?;
                let value = if self.keyword("default") {
                    None
                } else {
                    Some(self.expr(0, 0)?)
                };
                assignments.push((column, value));
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            Some(ConflictUpdate {
                assignments,
                filter: self.filter()?,
            })
        };
        Ok(Some(Box::new(ConflictClause { target, update })))
    }
}

impl StoredTable {
    pub(super) fn upsert(
        &self,
        name: &str,
        clause: ConflictClause,
        rows: Vec<Row>,
        mut projection: Projection,
    ) -> Result<PreparedInsert> {
        let mut slots = vec![];
        for col in clause.target {
            let slot = self.slot(&col)?;
            if slots.contains(&slot) {
                return Err(format!("duplicate conflict column {col}"));
            }
            slots.push(slot);
        }
        let target = crate::query::constraint::conflict_target(&self.constraints, &slots)?;
        if clause.update.is_none() {
            crate::query::constraint::check_required(&self.constraints, &rows)?;
        }
        let mut assignments = vec![];
        let mut filter = None;
        if let Some(update) = clause.update {
            let mut bindings = self.bindings(name);
            let width = bindings.len();
            bindings.extend(self.bindings("excluded").into_iter().map(|mut b| {
                b.visible = None;
                b.offset(width)
            }));
            let columns = self.table.types.repeat(2);
            let bind = |expr: &mut Expr| expr.bind(&bindings, &columns);
            for (col, expr) in update.assignments {
                let slot = self.slot(&col)?;
                if assignments.iter().any(|(i, _)| *i == slot) {
                    return Err(format!("duplicate assignment to {col}"));
                }
                let mut expr = expr.unwrap_or_else(|| Expr::Literal(self.defaults[slot].clone()));
                bind(&mut expr)?;
                assignments.push((slot, expr));
            }
            filter = update.filter;
            if let Some(expr) = &mut filter {
                bind(expr)?;
            }
        }

        let stored = &self.table.data.rows;
        let mut inserts = vec![];
        let mut updates = std::collections::BTreeMap::new();
        {
            // Match against the statement snapshot, never against earlier SET results.
            let existing: HashMap<_, _> = stored
                .iter()
                .enumerate()
                .filter(|(_, row)| !target.has_null(row))
                .map(|(i, row)| (target.key(row), i))
                .collect();
            let mut seen = HashSet::new();
            for row in rows {
                if target.has_null(&row) {
                    inserts.push(row);
                    continue;
                }
                let key = target.key(&row);
                let index = existing.get(&key).copied();
                // Keep one complete input row per key before testing WHERE.
                if !seen.insert(key) {
                    continue;
                }
                let Some(i) = index else {
                    inserts.push(row);
                    continue;
                };
                if assignments.is_empty() {
                    continue;
                }
                let mut input = stored[i].clone();
                input.extend(row);
                if let Some(expr) = &filter
                    && !expr.matches_filter(&input, true)?
                {
                    continue;
                }
                let mut updated = stored[i].clone();
                for (slot, expr) in &assignments {
                    updated[*slot] = expr.eval(&input)?.cast(self.table.types[*slot])?;
                }
                updates.insert(i, updated);
            }
        }
        // Validate all keys (including non-target keys) before publishing any writes.
        let result = stored
            .iter()
            .enumerate()
            .map(|(i, row)| updates.get(&i).unwrap_or(row))
            .chain(&inserts);
        for key in &self.constraints {
            key.check(result.clone())?;
        }
        if !projection.exprs.is_empty() {
            for row in updates.values().chain(&inserts) {
                projection.push(row)?;
            }
        }
        projection.set_count(updates.len() + inserts.len())?;
        Ok(PreparedInsert {
            rows: inserts,
            updates,
            output: projection.result,
        })
    }

    pub(in crate::query) fn apply_upsert_updates(
        &mut self,
        updates: std::collections::BTreeMap<usize, Row>,
        pending: Option<&mut super::PendingUpdates>,
    ) {
        let versions = self.versions();
        if let Some(pending) = pending {
            for (&i, row) in &updates {
                if versions[i].0 >= pending.first_private_id {
                    continue;
                }
                let changed = (0..row.len()).filter(|&slot| {
                    super::PendingUpdates::changed(&self.table.data.rows[i][slot], &row[slot])
                });
                if !changed.clone().any(|slot| self.indexed(slot)) {
                    for slot in changed {
                        pending.record(self, slot);
                    }
                }
            }
        }
        let rows = &mut Arc::make_mut(&mut self.table).data.rows;
        let versions = Arc::make_mut(&mut self.versions).get_mut().unwrap();
        for (i, row) in updates {
            rows[i] = row;
            versions[i].1 += 1;
        }
        self.rebuild_indexes();
    }
}

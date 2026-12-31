use super::{Expr, Parser, PreparedInsert, Projection, Result, StoredTable};
use crate::{Row, Token};
use std::collections::{HashMap, HashSet};

pub(crate) struct ConflictClause {
    target: Vec<String>,
    update: Option<ConflictUpdate>,
}

impl ConflictClause {
    pub(super) fn is_replace(&self) -> bool {
        matches!(self.update, Some(ConflictUpdate::Replace))
    }

    pub(super) fn ignore_all_keys(&self) -> bool {
        self.target.is_empty() && self.update.is_none()
    }
}

enum ConflictUpdate {
    Replace,
    Set {
        assignments: Vec<(String, Option<Expr>)>,
        filter: Option<Expr>,
    },
}

impl Parser {
    pub(in crate::query) fn conflict_clause(
        &mut self,
        replace: bool,
    ) -> Result<Option<Box<ConflictClause>>> {
        if replace {
            if self.at_keyword(0, "on") {
                return Err("Parser Error: Cannot combine OR REPLACE and ON CONFLICT".into());
            }
            return Ok(Some(Box::new(ConflictClause {
                target: vec![],
                update: Some(ConflictUpdate::Replace),
            })));
        }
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
            Some(ConflictUpdate::Set {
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
        mut bindings: Vec<crate::Binding>,
        clause: ConflictClause,
        destinations: Option<&[usize]>,
        rows: Vec<Row>,
        mut projection: Projection,
    ) -> Result<PreparedInsert> {
        let replace = clause.is_replace();
        let mut slots = vec![];
        for col in clause.target {
            let slot = self.slot(&col)?;
            if slots.contains(&slot) {
                return Err(format!("duplicate conflict column {col}"));
            }
            slots.push(slot);
        }
        let target = crate::query::constraint::conflict_target(&self.constraints, &slots)?;
        let do_nothing = clause.update.is_none();
        if do_nothing {
            crate::query::constraint::check_required(&self.constraints, &rows)?;
        }
        let mut assignments = vec![];
        let mut filter = None;
        if let Some(ConflictUpdate::Set {
            assignments: values,
            filter: predicate,
        }) = clause.update
        {
            let width = bindings.len();
            bindings.extend(
                self.bindings("excluded")
                    .into_iter()
                    .filter(|b| !self.generated.contains(b.slot))
                    .map(|mut b| {
                        b.visible = None;
                        b.offset(width)
                    }),
            );
            let columns = self.table.types.repeat(2);
            let bind = |expr: &mut Expr| expr.bind(&bindings, &columns);
            for (col, expr) in values {
                let slot = self.update_slot(&col)?;
                if assignments.iter().any(|(i, _)| *i == slot) {
                    return Err(format!("duplicate assignment to {col}"));
                }
                let mut expr = expr.unwrap_or_else(|| Expr::Literal(self.defaults[slot].clone()));
                bind(&mut expr)?;
                assignments.push((slot, expr));
            }
            filter = predicate;
            if let Some(expr) = &mut filter {
                bind(expr)?;
            }
        } else if replace {
            // Only supplied non-key fields overwrite a match, not omitted defaults.
            let width = self.table.types.len();
            let replace = |slot| {
                if !target.includes(slot) {
                    assignments.push((slot, Expr::Slot(width + slot)));
                }
            };
            if let Some(slots) = destinations {
                slots.iter().copied().for_each(replace);
            } else {
                (0..width).for_each(replace);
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
                if do_nothing {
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
        let returning_replacement = replace && !projection.exprs.is_empty();
        self.generated.validate(
            &bindings,
            &self.table.types,
            updates.values(),
            (!returning_replacement).then_some(assignments.as_slice()),
        )?;
        if replace {
            self.generated
                .validate(&bindings, &self.table.types, inserts.iter(), None)?;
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
            // DuckDB reserves distinct RETURNING streams for both actions, even
            // when only one has rows. Generated constraints run before either.
            if replace {
                projection.initialize_random();
            }
            for row in updates.values() {
                projection.push(row)?;
            }
            if replace {
                projection.restart_random();
            }
            for row in &inserts {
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
    ) {
        self.versions();
        for (i, row) in updates {
            self.table.data.rows[i] = row;
            self.versions.get_mut().unwrap()[i].1 += 1;
        }
    }
}

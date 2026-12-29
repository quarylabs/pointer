use super::{Catalog, Expr, Output, Parser, Projection, Result, StoredTable, Token, Type, Value};
use crate::query::{Condition, Input, Join, MAX_PRODUCT_ROWS, Source};
use crate::{Binding, Row};
use std::collections::BTreeMap;
use std::sync::Arc;

pub(crate) struct Merge {
    target: String,
    alias: String,
    source: Source,
    condition: Condition,
    clauses: Vec<Clause<Write>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Side {
    Matched,
    SourceOnly,
    TargetOnly,
}

struct Clause<W> {
    side: Side,
    guard: Option<Expr>,
    action: Action<W>,
}

enum Action<W> {
    Update(W),
    Insert(W),
    Delete,
    Nothing,
    Error,
}

#[derive(Default)]
struct Write {
    columns: Option<Vec<String>>,
    values: Option<Vec<Option<Expr>>>,
}

type Assignments = Vec<(usize, Expr)>;

impl Parser {
    fn merge_value(&mut self) -> Result<Option<Expr>> {
        if self.keyword("default") {
            Ok(None)
        } else {
            self.expr(0, 0).map(Some)
        }
    }

    fn merge_position(&mut self) -> Result<Write> {
        if self.keyword("by") {
            self.require("position")?;
        }
        Ok(Write::default())
    }

    fn merge_insert(&mut self) -> Result<Write> {
        if self.keyword("default") {
            self.require("values")?;
            return Ok(Write {
                columns: Some(vec![]),
                values: Some(vec![]),
            });
        }
        if self.eat(Token::Mul) {
            return Ok(Write::default());
        }
        let columns = self.insert_columns()?;
        if columns.is_none() && !self.at_keyword(0, "values") {
            return self.merge_position();
        }
        self.require("values")?;
        self.expect(Token::LParen)?;
        let mut values = vec![self.merge_value()?];
        while self.eat(Token::Comma) {
            values.push(self.merge_value()?);
        }
        self.expect(Token::RParen)?;
        Ok(Write {
            columns,
            values: Some(values),
        })
    }

    pub(in crate::query) fn merge_into(&mut self) -> Result<Merge> {
        self.require("into")?;
        let target = self.ident()?;
        let alias = self.table_alias()?.unwrap_or_else(|| target.clone());
        self.require("using")?;
        let source = self.source(0)?;
        if source.qualifier() == Some(&alias) {
            return Err(format!("duplicate table alias {alias}").into());
        }
        let condition = self.join_condition(Join::Inner)?;
        let mut clauses: Vec<Clause<Write>> = vec![];
        loop {
            self.require("when")?;
            let side = if self.keyword("matched") {
                Side::Matched
            } else {
                self.require("not")?;
                self.require("matched")?;
                if !self.keyword("by") || self.keyword("target") {
                    Side::SourceOnly
                } else {
                    self.require("source")?;
                    Side::TargetOnly
                }
            };
            if clauses.iter().any(|c| c.side == side && c.guard.is_none()) {
                return Err("unreachable MERGE clause".into());
            }
            let guard = self.keyword("and").then(|| self.expr(0, 0)).transpose()?;
            self.require("then")?;
            let action = if self.keyword("error") {
                Action::Error
            } else if self.keyword("do") {
                self.require("nothing")?;
                Action::Nothing
            } else if self.keyword("insert") {
                Action::Insert(self.merge_insert()?)
            } else if side == Side::SourceOnly {
                return Err("no target row for MERGE action".into());
            } else if self.keyword("delete") {
                Action::Delete
            } else {
                self.require("update")?;
                let write = if self.keyword("set") {
                    if self.eat(Token::Mul) {
                        Write::default()
                    } else {
                        let (columns, values) =
                            self.assignments(Self::merge_value)?.into_iter().unzip();
                        Write {
                            columns: Some(columns),
                            values: Some(values),
                        }
                    }
                } else {
                    self.merge_position()?
                };
                Action::Update(write)
            };
            clauses.push(Clause {
                side,
                guard,
                action,
            });
            if !self.at_keyword(0, "when") {
                break;
            }
        }
        Ok(Merge {
            target,
            alias,
            source,
            condition,
            clauses,
        })
    }
}

impl StoredTable {
    fn bind_merge(
        &self,
        alias: &str,
        source: &Input<'_>,
        condition: Condition,
        clauses: Vec<Clause<Write>>,
    ) -> Result<(Vec<Expr>, Vec<Clause<Assignments>>)> {
        let target = self.bindings(alias);
        let width = target.len();
        let mut joined = target.clone();
        joined.extend(source.names.iter().cloned().map(|b| b.offset(width)));
        let mut types = self.table.types.clone();
        types.extend_from_slice(&source.columns);
        let mut predicates = vec![];
        match condition {
            Condition::On(expr) => predicates.push(expr),
            Condition::Using(keys) => {
                let preserve_target = clauses.iter().any(|c| c.side == Side::TargetOnly);
                let preserve_source = clauses.iter().any(|c| c.side == Side::SourceOnly);
                for key in keys {
                    let (index, left) = Binding::using_key(&target, &key)?;
                    let (source_index, right) = Binding::using_key(&source.names, &key)?;
                    // Source is the left input. A right join exposes the target
                    // key; for a full join prefer the input with the common type.
                    let target_key = preserve_target
                        && (!preserve_source
                            || types[left].common(source.columns[right]) == types[left]);
                    let hidden = if target_key {
                        width + source_index
                    } else {
                        index
                    };
                    joined[hidden].visible = None;
                    predicates.push(Expr::Binary(
                        Box::new(Expr::Slot(width + right)),
                        Token::Eq,
                        Box::new(Expr::Slot(left)),
                    ));
                }
            }
            Condition::Cross => unreachable!(),
        }
        for predicate in &mut predicates {
            predicate.bind(&joined, &types)?;
        }
        let mut bound = vec![];
        for Clause {
            side,
            mut guard,
            action,
        } in clauses
        {
            let (names, columns) = match side {
                Side::Matched => (&joined, &types),
                Side::SourceOnly => (&source.names, &source.columns),
                Side::TargetOnly => (&target, &self.table.types),
            };
            if let Some(expr) = &mut guard {
                expr.bind(names, columns)?;
            }
            let bind = |write: Write| -> Result<Assignments> {
                let slots = self
                    .insert_slots(write.columns)?
                    .unwrap_or_else(|| (0..width).collect());
                let values = match write.values {
                    Some(values) => values,
                    None if side == Side::TargetOnly => {
                        return Err("no source for positional MERGE".into());
                    }
                    None => {
                        let offset = if side == Side::Matched { width } else { 0 };
                        (offset..columns.len())
                            .map(|i| Some(Expr::Slot(i)))
                            .collect()
                    }
                };
                if slots.len() != values.len() {
                    return Err("MERGE column count mismatch".into());
                }
                slots
                    .into_iter()
                    .zip(values)
                    .map(|(slot, value)| {
                        let mut expr =
                            value.unwrap_or_else(|| Expr::Literal(self.defaults[slot].clone()));
                        expr.bind(names, columns)?;
                        Ok((slot, expr))
                    })
                    .collect()
            };
            let action = match action {
                Action::Update(write) => Action::Update(bind(write)?),
                Action::Insert(write) => Action::Insert(bind(write)?),
                Action::Delete => Action::Delete,
                Action::Nothing => Action::Nothing,
                Action::Error => Action::Error,
            };
            bound.push(Clause {
                side,
                guard,
                action,
            });
        }
        Ok((predicates, bound))
    }
}

#[derive(Default)]
struct Changes {
    updates: BTreeMap<usize, Row>,
    rewrite: Option<(usize, usize)>,
    deletes: Vec<usize>,
    inserts: Vec<Row>,
    count: usize,
}

impl Changes {
    fn stage(
        &mut self,
        table: &StoredTable,
        clauses: &[Clause<Assignments>],
        side: Side,
        index: Option<usize>,
        row: &[Value],
    ) -> Result<()> {
        for (branch, clause) in clauses.iter().enumerate().filter(|(_, c)| c.side == side) {
            if let Some(guard) = &clause.guard
                && !guard.matches_filter(row, true)?
            {
                continue;
            }
            let evaluate = |mut image: Row, assignments: &Assignments| -> Result<Row> {
                for (slot, expr) in assignments {
                    image[*slot] = expr.eval(row)?.cast(table.table.types[*slot])?;
                    if image[*slot] == Value::Null
                        && table.constraints.iter().any(|c| c.requires_value(*slot))
                    {
                        return Err("Constraint Error: NOT NULL constraint failed".into());
                    }
                }
                Ok(image)
            };
            match &clause.action {
                Action::Nothing => break,
                Action::Error => {
                    let kind = match side {
                        Side::Matched => "MATCHED",
                        Side::SourceOnly => "NOT MATCHED",
                        Side::TargetOnly => "NOT MATCHED BY SOURCE",
                    };
                    return Err(
                        format!("Constraint Error: Merge error condition WHEN {kind}").into(),
                    );
                }
                Action::Insert(values) => {
                    self.inserts.push(evaluate(table.defaults.clone(), values)?)
                }
                Action::Delete => {
                    let i = index.unwrap();
                    if self.rewrite.is_none_or(|(index, _)| index != i)
                        && self.deletes.last() != Some(&i)
                    {
                        self.deletes.push(i);
                    }
                }
                Action::Update(values) => {
                    let i = index.unwrap();
                    let original = &table.table.data.rows[i];
                    let image = evaluate(self.updates.get(&i).unwrap_or(original).clone(), values)?;
                    if self.deletes.last() == Some(&i) {
                        return Err("Conflict on update!".into());
                    }
                    // Key and LIST updates replace a row in DuckDB. Repeated hits
                    // in one action use the first image; another action conflicts.
                    if let Some((index, prior)) = self.rewrite
                        && index == i
                    {
                        if prior != branch {
                            return Err("Conflict on update!".into());
                        }
                        self.count += 1;
                        break;
                    }
                    if values.iter().any(|(slot, _)| {
                        matches!(table.table.types[*slot], Type::List(..))
                            || table.constraints.iter().any(|key| key.indexes(*slot))
                    }) {
                        self.rewrite = Some((i, branch));
                    }
                    self.updates.insert(i, image);
                }
            }
            self.count += 1;
            break;
        }
        Ok(())
    }
}

impl Catalog {
    pub(in crate::query) fn merge_into(&mut self, plan: Merge) -> Result<Output> {
        let table = self
            .tables
            .get(&plan.target)
            .ok_or_else(|| format!("unknown table {}", plan.target))?;
        let source = self.scan(plan.source, &mut None)?;
        let (predicates, clauses) =
            table.bind_merge(&plan.alias, &source, plan.condition, plan.clauses)?;
        let rows = &table.table.data.rows;
        if rows.len().saturating_mul(source.rows.len().max(1)) > MAX_PRODUCT_ROWS {
            return Err("cross product limit".into());
        }
        let mut changes = Changes::default();
        let mut seen = vec![false; source.rows.len()];
        // Scan in target order so deletes are unique and sorted. A match consumes
        // both sides even if no WHEN guard selects an action.
        for (i, target) in rows.iter().enumerate() {
            let mut matched = false;
            let mut pair = target.clone();
            'pairs: for (src, seen) in source.rows.iter().zip(&mut seen) {
                pair.truncate(target.len());
                pair.extend_from_slice(src);
                for predicate in &predicates {
                    if !predicate.matches_filter(&pair, true)? {
                        continue 'pairs;
                    }
                }
                *seen = true;
                matched = true;
                changes.stage(table, &clauses, Side::Matched, Some(i), &pair)?;
            }
            if !matched {
                changes.stage(table, &clauses, Side::TargetOnly, Some(i), target)?;
            }
        }
        for (src, seen) in source.rows.iter().zip(seen) {
            if !seen {
                changes.stage(table, &clauses, Side::SourceOnly, None, src)?;
            }
        }
        super::Table::cast_rows(&table.table.types, &mut changes.inserts)?;
        let mut output = Projection::bind(table, &plan.alias, vec![])?;
        output.set_count(changes.count)?;
        if changes.count != 0 {
            for key in &table.constraints {
                let remaining = rows
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| changes.deletes.binary_search(i).is_err())
                    .map(|(i, row)| changes.updates.get(&i).unwrap_or(row));
                key.check(remaining.chain(&changes.inserts))?;
            }
            let stored = Arc::make_mut(self.tables.get_mut(&plan.target).unwrap());
            if !changes.updates.is_empty() {
                stored.apply_upsert_updates(changes.updates);
            }
            stored.delete(changes.deletes);
            stored.append(changes.inserts);
        }
        Ok(output.result)
    }
}

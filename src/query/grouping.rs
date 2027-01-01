use super::{Expr, GroupKey, Parser, Result, Token, Type, Value, check_union_size};
use crate::{Binding, Row};
use std::collections::{HashMap, hash_map::Entry};

const MAX_SETS: usize = 65_535;

#[derive(Clone)]
pub(crate) enum GroupBy {
    Sets(Vec<Vec<Expr>>),
    Cube(Vec<Expr>),
}

pub(super) fn emits_on_empty(group: Option<&GroupBy>, items: &[super::Item]) -> bool {
    match group {
        Some(GroupBy::Cube(_)) => true,
        Some(GroupBy::Sets(sets)) => sets.iter().any(Vec::is_empty),
        None => items
            .iter()
            .any(|item| matches!(item, super::Item::Aggregate(..))),
    }
}

impl Parser {
    fn group_columns(&mut self) -> Result<Vec<Expr>> {
        let mut keys = vec![self.expr(0, 0)?];
        while self.eat(Token::Comma) {
            keys.push(self.expr(0, 0)?);
        }
        Ok(keys)
    }

    pub(super) fn group_by(&mut self) -> Result<GroupBy> {
        if self.function("cube") {
            let keys = self.group_columns()?;
            self.expect(Token::RParen)?;
            if keys.len() >= 16 {
                return Err("maximum grouping set count of 65535 exceeded".into());
            }
            return Ok(GroupBy::Cube(keys));
        }
        if !self.at_keyword(1, "sets") || !self.keyword("grouping") {
            return Ok(GroupBy::Sets(vec![self.group_columns()?]));
        }
        self.require("sets")?;
        self.expect(Token::LParen)?;
        let mut sets = vec![];
        loop {
            if sets.len() == MAX_SETS {
                return Err("maximum grouping set count of 65535 exceeded".into());
            }
            sets.push(if !self.eat(Token::LParen) {
                vec![self.expr(0, 0)?]
            } else if self.eat(Token::RParen) {
                vec![]
            } else {
                let keys = self.group_columns()?;
                self.expect(Token::RParen)?;
                keys
            });
            if !self.eat(Token::Comma) {
                break;
            }
        }
        self.expect(Token::RParen)?;
        Ok(GroupBy::Sets(sets))
    }
}

impl GroupBy {
    pub(super) fn bind(self, names: &[Binding], columns: &[Type]) -> Result<Vec<Vec<usize>>> {
        let bind = |mut key: Expr| {
            key.bind(names, columns)?;
            let Expr::Slot(slot) = key else {
                return Err("expected GROUP BY column".to_string());
            };
            if columns[slot] == Type::Mixed {
                return Err("unsupported mixed GROUP BY types".into());
            }
            Ok(slot)
        };
        match self {
            Self::Sets(sets) => sets
                .into_iter()
                .map(|set| set.into_iter().map(bind).collect())
                .collect(),
            Self::Cube(keys) => {
                let slots = keys.into_iter().map(bind).collect::<Result<Vec<_>>>()?;
                let mut sets = vec![vec![]];
                for slot in slots {
                    for i in 0..sets.len() {
                        let mut next = sets[i].clone();
                        next.push(slot);
                        sets.push(next);
                    }
                }
                Ok(sets)
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum SharedInput {
    Value,
    Predicate,
    Measure,
    Weight,
}

pub(super) fn materialize_inputs(
    rows: &[Row],
    filter: Option<Expr>,
    inputs: &[(Expr, SharedInput)],
    retained: &[bool],
) -> Result<Vec<Row>> {
    let mut selected = Vec::new();
    for row in rows {
        if let Some(x) = &filter
            && !x.matches_filter(row, true)?
        {
            continue;
        }
        let mut extended = Vec::new();
        extended
            .try_reserve_exact(row.len() + inputs.len())
            .map_err(|_| "not enough memory for grouping inputs")?;
        // Keep slot offsets without copying unused strings or lists.
        extended.extend(row.iter().zip(retained).map(|(value, &keep)| {
            if keep { value.clone() } else { Value::Null }
        }));
        for (expr, input) in inputs {
            extended.push(match input {
                SharedInput::Predicate => Value::Bool(expr.matches_filter(row, true)?),
                // The denominator evaluates its weight only for non-NULL measures.
                SharedInput::Weight if extended.last() == Some(&Value::Null) => Value::Null,
                _ => expr.eval(row)?,
            });
        }
        selected
            .try_reserve(1)
            .map_err(|_| "not enough memory for grouping inputs")?;
        selected.push(extended);
    }
    Ok(selected)
}

pub(super) fn aggregate_sets(
    sets: &[Vec<usize>],
    rows: &[Row],
    columns: &[Type],
    filter: Option<&Expr>,
    prior: usize,
    project: impl Fn(&[Value]) -> Result<Row>,
    mut update: impl FnMut(usize, &mut Row, &Row, bool) -> Result<()>,
) -> Result<Vec<Row>> {
    // For nonempty input, every set emits at least one row. An ordered
    // integer key can prove the output is too large before building a hash table.
    if filter.is_none()
        && !rows.is_empty()
        && prior + rows.len() + sets.len() > super::MAX_PRODUCT_ROWS
        && let Some(&slot) = sets.iter().flatten().find(|&&i| columns[i].integer())
    {
        let mut count = 0;
        if super::ordered_unique(rows, slot, Value::integer, |_| count += 1) {
            check_union_size(prior, count + sets.len() - 1)?;
        }
    }
    let memory_error = |_| "not enough memory for grouping sets";
    let mut selected = vec![];
    selected
        .try_reserve_exact(rows.len())
        .map_err(memory_error)?;
    for row in rows {
        if let Some(x) = filter
            && !x.matches_filter(row, true)?
        {
            continue;
        }
        selected.push(row);
    }
    let mut out = vec![];
    let mut projected = vec![Value::Null; columns.len()];
    // Each occurrence gets its own groups, even for identical sets. Global
    // output indices keep DISTINCT and reduction state separate across sets.
    for set in sets {
        if set.is_empty() {
            let index = out.len();
            check_union_size(prior, index + 1)?;
            out.try_reserve(1).map_err(memory_error)?;
            let mut state = project(&projected)?;
            for (i, row) in selected.iter().enumerate() {
                update(index, &mut state, row, i == 0)?;
            }
            out.push(state);
            continue;
        }
        let mut groups = HashMap::new();
        for (i, &row) in selected.iter().enumerate() {
            let mut key = Vec::new();
            key.try_reserve_exact(set.len()).map_err(memory_error)?;
            key.extend(set.iter().map(|&i| GroupKey::typed(&row[i], columns[i])));
            groups.try_reserve(1).map_err(memory_error)?;
            let index = match groups.entry(key) {
                Entry::Occupied(e) => *e.get(),
                Entry::Vacant(e) => {
                    check_union_size(prior, out.len() + 1)?;
                    for &i in set {
                        projected[i] = if columns[i] == Type::Double {
                            row[i].clone().cast(Type::Double)?
                        } else {
                            row[i].clone()
                        };
                    }
                    out.try_reserve(1).map_err(memory_error)?;
                    out.push(project(&projected)?);
                    *e.insert(out.len() - 1)
                }
            };
            update(index, &mut out[index], row, i == 0)?;
        }
        for &i in set {
            projected[i] = Value::Null;
        }
    }
    Ok(out)
}

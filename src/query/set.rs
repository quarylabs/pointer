use super::{GroupKey, Parser, Result, Table, Term, Type, Value, check_union_size};
use std::collections::{HashMap, HashSet, hash_map::Entry};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum SetOp {
    Union { all: bool },
    Except { all: bool },
    Intersect { all: bool },
}

impl Parser {
    pub(super) fn set_op(&mut self) -> Option<SetOp> {
        let op: fn(bool) -> SetOp = if self.keyword("union") {
            |all| SetOp::Union { all }
        } else if self.keyword("except") {
            |all| SetOp::Except { all }
        } else if self.keyword("intersect") {
            |all| SetOp::Intersect { all }
        } else {
            return None;
        };
        let all = self.keyword("all");
        if !all {
            self.keyword("distinct");
        }
        Some(op(all))
    }
}

// Fold INTERSECT groups first, then UNION and EXCEPT left to right.
// Flat chains do not consume stack or require retaining all input tables.
pub(super) fn evaluate(
    terms: Vec<Term>,
    ops: Vec<SetOp>,
    mut run: impl FnMut(Term, usize, &mut Vec<Vec<String>>) -> Result<Table>,
) -> Result<(Table, Vec<Vec<String>>)> {
    // UNION ALL alone defers floating and mixed casts to the destination.
    let compare = ops
        .iter()
        .any(|op| !matches!(op, SetOp::Union { all: true }));
    let mut names = Vec::new();
    let mut terms = terms.into_iter();
    let mut next = |prior| -> Result<Table> {
        let mut nested = vec![];
        let mut table = run(
            terms.next().expect("operand for each operator"),
            prior,
            &mut nested,
        )?;
        // VALUES can carry integers in a DOUBLE column. Stage the operand's
        // declared type before a wider set cast (e.g. to VARCHAR).
        if compare {
            Table::cast_set(&table.types, &mut table.data.rows)?;
        }
        names.push(std::mem::take(&mut table.data.names));
        names.append(&mut nested);
        Ok(table)
    };
    if ops.is_empty() {
        return Ok((next(0)?, names));
    }
    let mut group = |prior, ops: &mut &[SetOp]| -> Result<Table> {
        let mut left = next(if matches!(ops.first(), Some(SetOp::Intersect { .. })) {
            0
        } else {
            prior
        })?;
        while let [SetOp::Intersect { all }, rest @ ..] = *ops {
            left.filter_set(next(0)?, true, *all)?;
            *ops = rest;
        }
        Ok(left)
    };
    let mut ops = ops.as_slice();
    let mut result = group(0, &mut ops)?;
    while let Some((&op, rest)) = ops.split_first() {
        ops = rest;
        match op {
            SetOp::Union { all } => {
                let right = group(result.data.rows.len(), &mut ops)?;
                check_union_size(result.data.rows.len(), right.data.rows.len())?;
                result.set_types(&right, compare)?;
                result.data.rows.extend(right.data.rows);
                // Like-kind UNION chains share one type resolution and distinct pass.
                if compare && ops.first() != Some(&op) {
                    Table::cast_set(&result.types, &mut result.data.rows)?;
                    if !all {
                        let mut seen = HashSet::new();
                        result.data.rows.retain(|row| seen.insert(key(row)));
                    }
                }
            }
            SetOp::Except { all } => result.filter_set(group(0, &mut ops)?, false, all)?,
            SetOp::Intersect { .. } => unreachable!(),
        }
    }
    Ok((result, names))
}

fn key(row: &[Value]) -> Vec<GroupKey> {
    row.iter().map(GroupKey::new).collect()
}

impl Table {
    fn set_types(&mut self, other: &Self, compare: bool) -> Result<()> {
        if self.types.len() != other.types.len() {
            return Err("set operation width mismatch".into());
        }
        for (left, right) in self.types.iter_mut().zip(&other.types) {
            *left = match (*left, *right) {
                (a, b) if !compare => a.common(b),
                (Type::Mixed, _) | (_, Type::Mixed) => return Err("mixed set operand".into()),
                (Type::Text, _) | (_, Type::Text) => Type::Text,
                (Type::Bool, t) | (t, Type::Bool) if t != Type::Null => t,
                (Type::Float, t) | (t, Type::Float) if t.integer() => Type::Float,
                (a, b) => a.common(b),
            };
        }
        Ok(())
    }

    fn cast_set(types: &[Type], rows: &mut [crate::Row]) -> Result<()> {
        for row in rows {
            for (value, &ty) in row.iter_mut().zip(types) {
                if value.ty() != ty {
                    let mut input = std::mem::replace(value, Value::Null);
                    if let Value::Bool(b) = input
                        && ty != Type::Text
                    {
                        input = Value::Int(i32::from(b));
                    }
                    *value = input.cast(ty)?;
                }
            }
        }
        Ok(())
    }

    fn filter_set(&mut self, mut right: Self, intersect: bool, all: bool) -> Result<()> {
        self.set_types(&right, true)?;
        Self::cast_set(&self.types, &mut self.data.rows)?;
        Self::cast_set(&self.types, &mut right.data.rows)?;
        let mut counts = HashMap::new();
        for row in right.data.rows {
            *counts.entry(key(&row)).or_insert(0usize) += 1;
        }
        self.data.rows.retain(|row| {
            if all {
                let matched = counts.get_mut(&key(row)).is_some_and(|count| {
                    let found = *count > 0;
                    *count = count.saturating_sub(1);
                    found
                });
                matched == intersect
            } else {
                match counts.entry(key(row)) {
                    Entry::Occupied(e) if intersect => {
                        e.remove();
                        true
                    }
                    Entry::Vacant(e) if !intersect => {
                        e.insert(0);
                        true
                    }
                    _ => false,
                }
            }
        });
        Ok(())
    }
}

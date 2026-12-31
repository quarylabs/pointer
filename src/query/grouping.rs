use super::{Expr, GroupKey, Parser, Result, Token, Type, Value, check_union_size};
use crate::{Binding, Row};
use std::borrow::Cow;
use std::collections::{HashMap, hash_map::Entry};

const MAX_SETS: usize = 65_535;

pub(crate) enum GroupBy {
    List(Vec<Expr>),
    Sets(Vec<Vec<Expr>>),
    Cube(Vec<Expr>),
}

pub(super) fn emits_on_empty(group: Option<&GroupBy>, items: &[super::Item]) -> bool {
    match group {
        Some(GroupBy::Cube(_)) => true,
        Some(GroupBy::List(_)) => false,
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
            return Ok(GroupBy::List(self.group_columns()?));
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

pub(super) struct BoundGrouping {
    pub sets: Vec<Vec<usize>>,
    // Extra slots exist only in the projection scratch row, never in aggregate inputs.
    computed: Vec<(Expr, Type)>,
}

impl BoundGrouping {
    pub(super) fn initialize_random(&self) {
        for (expr, _) in &self.computed {
            expr.initialize_random();
        }
    }
}

impl GroupBy {
    pub(super) fn bind(
        self,
        names: &[Binding],
        columns: &[Type],
        projections: &mut [Expr],
        projection_type: impl Fn(usize) -> Result<Type>,
    ) -> Result<BoundGrouping> {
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
        let mut computed = Vec::new();
        let sets = match self {
            Self::List(keys) => {
                let bind_key = |key: Expr| {
                    let Expr::Literal(value) = &key else {
                        return bind(key);
                    };
                    let index = value
                        .integer()
                        .ok_or("expected integer GROUP BY position")?
                        .try_into()
                        .ok()
                        .and_then(|n: usize| n.checked_sub(1))
                        .filter(|&i| i < projections.len())
                        .ok_or("GROUP BY position out of range")?;
                    let ty = projection_type(index)?;
                    if ty == Type::Mixed {
                        return Err("unsupported mixed GROUP BY types".into());
                    }
                    let expr = &mut projections[index];
                    if let Expr::Slot(slot) = expr {
                        return Ok(*slot);
                    }
                    // Repeated ordinals now resolve to the same slot.
                    let slot = columns.len() + computed.len();
                    computed.push((std::mem::replace(expr, Expr::Slot(slot)), ty));
                    Ok(slot)
                };
                vec![keys.into_iter().map(bind_key).collect::<Result<_>>()?]
            }
            Self::Sets(sets) => sets
                .into_iter()
                .map(|set| set.into_iter().map(bind).collect())
                .collect::<Result<_>>()?,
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
                sets
            }
        };
        Ok(BoundGrouping { sets, computed })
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
    grouping: &BoundGrouping,
    rows: &[Row],
    columns: &[Type],
    filter: Option<&Expr>,
    prior: usize,
    project: impl Fn(&[Value]) -> Result<Row>,
    mut update: impl FnMut(usize, &mut Row, &Row, bool) -> Result<()>,
) -> Result<Vec<Row>> {
    let sets = &grouping.sets;
    // For nonempty input, every set emits at least one row. An ordered
    // integer key can prove the output is too large before building a hash table.
    if filter.is_none()
        && !rows.is_empty()
        && prior + rows.len() + sets.len() > super::MAX_PRODUCT_ROWS
        && let Some(&slot) = sets
            .iter()
            .flatten()
            .find(|&&i| i < columns.len() && columns[i].integer())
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
    let mut projected = vec![Value::Null; columns.len() + grouping.computed.len()];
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
            // VALUES may retain integer storage for DOUBLE inputs. Widen before
            // key arithmetic (notably //), without changing aggregate inputs.
            let mut input = Cow::Borrowed(row.as_slice());
            if !grouping.computed.is_empty() {
                for (slot, &ty) in columns.iter().enumerate() {
                    if ty == Type::Double && !matches!(row[slot], Value::Real(_) | Value::Null) {
                        input.to_mut()[slot] = row[slot].clone().cast(ty)?;
                    }
                }
            }
            for (slot, (expr, ty)) in grouping.computed.iter().enumerate() {
                let value = expr.eval(&input)?;
                projected[columns.len() + slot] = if *ty == Type::Double {
                    value.cast(*ty)?
                } else {
                    value
                };
            }
            key.extend(set.iter().map(|&i| {
                if i < columns.len() {
                    GroupKey::typed(&row[i], columns[i])
                } else {
                    GroupKey::new(&projected[i])
                }
            }));
            groups.try_reserve(1).map_err(memory_error)?;
            let index = match groups.entry(key) {
                Entry::Occupied(e) => *e.get(),
                Entry::Vacant(e) => {
                    check_union_size(prior, out.len() + 1)?;
                    for &i in set.iter().filter(|&&i| i < columns.len()) {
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

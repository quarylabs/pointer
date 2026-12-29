use super::{Expr, Parser, Result, SortKey, Token, Type, Value};
use crate::Row;
use std::cmp::Ordering;

pub(crate) struct Qualify {
    predicate: Predicate,
    pub(super) windows: Vec<Window>,
}

// Keep alias evaluation behind the same short-circuit as matches_filter.
enum Predicate {
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
    Leaf(Expr, Vec<usize>),
}

impl Predicate {
    fn new(expr: Expr) -> Self {
        match expr {
            Expr::And(l, r) => Self::And(Box::new(Self::new(*l)), Box::new(Self::new(*r))),
            Expr::Or(l, r) => Self::Or(Box::new(Self::new(*l)), Box::new(Self::new(*r))),
            expr => Self::Leaf(expr, vec![]),
        }
    }

    fn bind(
        &mut self,
        names: &[crate::Binding],
        aliases: &mut [super::SelectAlias],
        offset: usize,
        input_width: usize,
        columns: &[crate::Type],
    ) -> Result<()> {
        match self {
            Self::And(l, r) | Self::Or(l, r) => {
                l.bind(names, aliases, offset, input_width, columns)?;
                r.bind(names, aliases, offset, input_width, columns)
            }
            Self::Leaf(expr, slots) => {
                expr.bind_scope(names, aliases, offset, input_width, columns)?;
                for alias in aliases {
                    if std::mem::take(&mut alias.used) {
                        slots.push(alias.slot);
                    }
                }
                Ok(())
            }
        }
    }

    fn matches(&self, eval: &mut impl FnMut(&Expr, &[usize]) -> Result<bool>) -> Result<bool> {
        match self {
            Self::And(l, r) => Ok(l.matches(eval)? && r.matches(eval)?),
            Self::Or(l, r) => Ok(l.matches(eval)? || r.matches(eval)?),
            Self::Leaf(expr, slots) => eval(expr, slots),
        }
    }
}

impl Parser {
    pub(super) fn qualify(&mut self) -> Result<Option<Box<Qualify>>> {
        if !self.keyword("qualify") {
            return Ok(None);
        }
        self.qualify_windows = Some(Vec::new());
        let predicate = self.expr(0, 0)?;
        let windows = self.qualify_windows.take().unwrap();
        Ok(Some(Box::new(Qualify {
            predicate: Predicate::new(predicate),
            windows,
        })))
    }

    pub(crate) fn qualify_window(&mut self) -> Result<Option<usize>> {
        // Disable capture inside OVER: ranking functions cannot be nested.
        let Some(mut windows) = self.qualify_windows.take() else {
            return Ok(None);
        };
        let slot = self.ranking_window()?.map(|window| {
            windows.push(window);
            windows.len() - 1
        });
        self.qualify_windows = Some(windows);
        Ok(slot)
    }
}

impl Qualify {
    pub(super) fn bind(
        &mut self,
        names: &[crate::Binding],
        aliases: &mut [super::SelectAlias],
        columns: &[crate::Type],
        types: &[crate::Type],
    ) -> Result<()> {
        for window in &mut self.windows {
            for key in &mut window.keys {
                key.column.bind(names, columns)?;
            }
        }
        let mut scope = self.windows.iter().map(Window::ty).collect::<Vec<_>>();
        scope.extend_from_slice(columns);
        scope.extend_from_slice(types);
        self.predicate
            .bind(names, aliases, self.windows.len(), columns.len(), &scope)
    }

    pub(super) fn filter(
        self,
        input: &[&Row],
        output: &mut Vec<Row>,
        exprs: &[Expr],
        ranks: &[usize],
        project: impl Fn(&[Value]) -> Result<Row>,
    ) -> Result<()> {
        // Predicate slots: unprojected ranks, source columns, then SELECT aliases.
        let mut scope = Vec::new();
        let mut kept = 0;
        for (i, row) in input.iter().enumerate() {
            scope.clear();
            scope.extend(output[i].drain(exprs.len()..));
            scope.extend_from_slice(row);
            let offset = scope.len();
            scope.extend_from_slice(&output[i]);
            if !self.predicate.matches(&mut |predicate, slots| {
                for &slot in slots {
                    if !ranks.contains(&slot) {
                        scope[offset + slot] = exprs[slot].eval(row)?;
                    }
                }
                predicate.matches_filter(&scope, false)
            })? {
                continue;
            }
            let mut values = project(row)?;
            for &slot in ranks {
                values[slot] = output[i][slot].clone();
            }
            output[kept] = values;
            kept += 1;
        }
        output.truncate(kept);
        Ok(())
    }
}

enum Function {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
}

pub(crate) struct Window {
    function: Function,
    pub(super) keys: Vec<SortKey<Expr>>,
    partition_len: usize,
}

impl Parser {
    pub(super) fn ranking_window(&mut self) -> Result<Option<Window>> {
        let function = if self.function("row_number") {
            Function::RowNumber
        } else if self.function("rank") {
            Function::Rank
        } else if self.function("dense_rank") {
            Function::DenseRank
        } else if self.function("percent_rank") {
            Function::PercentRank
        } else {
            return Ok(None);
        };
        self.expect(Token::RParen)?;
        self.require("over")?;
        self.expect(Token::LParen)?;
        let mut keys = vec![];
        if self.keyword("partition") {
            self.require("by")?;
            loop {
                keys.push(SortKey {
                    column: self.expr(0, 0)?,
                    descending: false,
                    null_order: super::NullPlacement::Explicit(false),
                });
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        let partition_len = keys.len();
        if self.keyword("order") {
            self.require("by")?;
            loop {
                let expr = self.expr(0, 0)?;
                keys.push(self.sort_key(expr)?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        self.expect(Token::RParen)?;
        Ok(Some(Window {
            function,
            keys,
            partition_len,
        }))
    }
}

impl Window {
    pub(super) fn ty(&self) -> Type {
        match self.function {
            Function::PercentRank => Type::Double,
            _ => Type::Int,
        }
    }

    pub(super) fn apply(
        self,
        rows: &[&Row],
        output: &mut [Row],
        slot: usize,
        columns: &[super::Type],
    ) -> Result<()> {
        // Evaluate keys once, after WHERE. Validate before infallible sorting.
        let mut keys = Vec::new();
        for key in self.keys {
            let values = rows
                .iter()
                .map(|row| key.column.eval(row))
                .collect::<Result<Vec<_>>>()?;
            let mut sample = None;
            for value in values.iter().filter(|v| **v != Value::Null) {
                value.compare(sample.get_or_insert(value))?;
            }
            let ty = key.column.ty(columns);
            keys.push((key, values, ty));
        }

        let compare = |a: usize, b: usize, count: usize| {
            keys.iter()
                .take(count)
                .map(|(key, values, ty)| key.compare_as(&values[a], &values[b], *ty))
                .find(|ord| !ord.is_eq())
                .unwrap_or(Ordering::Equal)
        };
        // Stable ties use input order for ROW_NUMBER, never for peer equality.
        let mut indices: Vec<_> = (0..rows.len()).collect();
        indices.sort_by(|&a, &b| compare(a, b, keys.len()));
        for partition in indices.chunk_by(|&a, &b| compare(a, b, self.partition_len).is_eq()) {
            let mut peer_start = 0;
            let mut dense = 1;
            for (pos, &index) in partition.iter().enumerate() {
                if pos > 0 && !compare(partition[pos - 1], index, keys.len()).is_eq() {
                    peer_start = pos;
                    dense += 1;
                }
                let number = match self.function {
                    Function::RowNumber => pos + 1,
                    Function::Rank => peer_start + 1,
                    Function::DenseRank => dense,
                    Function::PercentRank => {
                        output[index][slot] = Value::Real(if partition.len() == 1 {
                            0.0
                        } else {
                            peer_start as f64 / (partition.len() - 1) as f64
                        });
                        continue;
                    }
                };
                output[index][slot] =
                    Value::Int(number.try_into().map_err(|_| "window rank overflow")?);
            }
        }
        Ok(())
    }
}

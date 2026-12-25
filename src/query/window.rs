use super::{Aggregate, Expr, Item, Parser, Result, SortKey, Token, Type, Value};
use crate::Row;
use std::cmp::Ordering;

// Keep shared extrema until QUALIFY decides which rows survive.
pub(super) struct PartitionValues {
    slot: usize,
    value_of: Vec<usize>,
    values: Vec<Value>,
}

pub(crate) struct Qualify {
    predicates: Vec<(Expr, Vec<usize>)>,
    pub(super) windows: Vec<Window>,
}

impl Parser {
    pub(super) fn qualify(&mut self) -> Result<Option<Box<Qualify>>> {
        if !self.keyword("qualify") {
            return Ok(None);
        }
        self.qualify_windows = Some(Vec::new());
        let predicate = self.expr(0, 0)?;
        let windows = self.qualify_windows.take().unwrap();
        // Keep alias evaluation behind the same short-circuit as matches_filter.
        fn split(expr: Expr, predicates: &mut Vec<(Expr, Vec<usize>)>) {
            if let Expr::And(left, right) = expr {
                split(*left, predicates);
                split(*right, predicates);
            } else {
                predicates.push((expr, vec![]));
            }
        }
        let mut predicates = vec![];
        split(predicate, &mut predicates);
        Ok(Some(Box::new(Qualify {
            predicates,
            windows,
        })))
    }

    pub(crate) fn qualify_window(&mut self) -> Result<Option<usize>> {
        // Disable capture inside OVER: windows cannot be nested.
        let Some(mut windows) = self.qualify_windows.take() else {
            return Ok(None);
        };
        let function = self.window_function()?;
        let slot = function.map(|f| self.over(f)).transpose()?.map(|window| {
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
        names: &[(Option<String>, String)],
        columns: &[Type],
        aliases: &mut [super::SelectAlias],
    ) -> Result<()> {
        for window in &mut self.windows {
            window.bind(names, columns)?;
        }
        for (predicate, slots) in &mut self.predicates {
            predicate.bind_scope(names, aliases, self.windows.len())?;
            for alias in aliases.iter_mut() {
                if std::mem::take(&mut alias.used) {
                    slots.push(alias.slot);
                }
            }
        }
        Ok(())
    }

    pub(super) fn filter(
        self,
        input: &[&Row],
        output: &mut Vec<Row>,
        exprs: &[Expr],
        window_slots: &[usize],
        deferred: &[PartitionValues],
        project: impl Fn(&[Value]) -> Result<Row>,
    ) -> Result<()> {
        // Predicate slots: unprojected windows, source columns, then SELECT aliases.
        let mut scope = Vec::new();
        let mut kept = 0;
        'rows: for (i, row) in input.iter().enumerate() {
            scope.clear();
            scope.extend(output[i].drain(exprs.len()..));
            scope.extend_from_slice(row);
            let offset = scope.len();
            scope.extend_from_slice(&output[i]);
            for column in deferred {
                let target = if column.slot < exprs.len() {
                    offset + column.slot
                } else {
                    column.slot - exprs.len()
                };
                scope[target] = column.values[column.value_of[i]].clone();
            }
            for (predicate, slots) in &self.predicates {
                for &slot in slots {
                    if !window_slots.contains(&slot) {
                        scope[offset + slot] = exprs[slot].eval(row)?;
                    }
                }
                if !predicate.matches_filter(&scope)? {
                    continue 'rows;
                }
            }
            let mut values = project(row)?;
            for &slot in window_slots {
                values[slot] = std::mem::replace(&mut scope[offset + slot], Value::Null);
            }
            output[kept] = values;
            kept += 1;
        }
        output.truncate(kept);
        Ok(())
    }
}

enum Ranking {
    RowNumber,
    Rank,
    DenseRank,
}

enum Function {
    Ranking(Ranking),
    Aggregate(Aggregate),
    Average(Expr),
}

pub(crate) struct Window {
    function: Function,
    result_type: Type,
    keys: Vec<SortKey<Expr>>,
    partition_len: usize,
}

impl Parser {
    pub(super) fn aggregate_or_window(&mut self) -> Result<Option<Item>> {
        let Some(function) = self.window_function()? else {
            return Ok(None);
        };
        if !self.keyword("over") {
            return match function {
                Function::Aggregate(agg) if !matches!(agg, Aggregate::Max(_)) => {
                    Ok(Some(Item::Aggregate(agg, self.alias()?)))
                }
                _ => Err("expected OVER".into()),
            };
        }
        let window = self.window_spec(function)?;
        Ok(Some(Item::Window(window, self.alias()?)))
    }

    fn window_function(&mut self) -> Result<Option<Function>> {
        let function = if self.function("row_number") {
            Function::Ranking(Ranking::RowNumber)
        } else if self.function("rank") {
            Function::Ranking(Ranking::Rank)
        } else if self.function("dense_rank") {
            Function::Ranking(Ranking::DenseRank)
        } else if self.function("count") {
            let arg = if self.eat(Token::Mul) || self.peek() == &Token::RParen {
                None
            } else {
                Some(self.expr(0, 0)?)
            };
            Function::Aggregate(Aggregate::Count(arg))
        } else if self.function("sum") {
            Function::Aggregate(Aggregate::Sum(self.expr(0, 0)?))
        } else if self.function("min") {
            Function::Aggregate(Aggregate::Min(self.expr(0, 0)?))
        } else if self.function("max") {
            Function::Aggregate(Aggregate::Max(self.expr(0, 0)?))
        } else if self.function("avg") {
            Function::Average(self.expr(0, 0)?)
        } else {
            return Ok(None);
        };
        self.expect(Token::RParen)?;
        Ok(Some(function))
    }

    fn over(&mut self, function: Function) -> Result<Window> {
        self.require("over")?;
        self.window_spec(function)
    }

    fn window_spec(&mut self, function: Function) -> Result<Window> {
        self.expect(Token::LParen)?;
        let mut keys = vec![];
        if self.keyword("partition") {
            self.require("by")?;
            loop {
                keys.push(SortKey {
                    column: self.expr(0, 0)?,
                    descending: false,
                    nulls_first: false,
                });
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        let partition_len = keys.len();
        if self.keyword("order") {
            if !matches!(
                function,
                Function::Ranking(_) | Function::Aggregate(Aggregate::Sum(..) | Aggregate::Max(_))
            ) {
                return Err("ORDER BY is only supported for ranking, SUM and MAX windows".into());
            }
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
        Ok(Window {
            result_type: Type::Null,
            function,
            keys,
            partition_len,
        })
    }
}

impl Window {
    pub(super) fn bind(
        &mut self,
        names: &[(Option<String>, String)],
        columns: &[Type],
    ) -> Result<Type> {
        for key in &mut self.keys {
            key.column.bind(names)?;
        }
        self.result_type = match &mut self.function {
            Function::Aggregate(agg) => agg.bind(names, columns)?,
            Function::Average(x) => {
                x.bind(names)?;
                match x.ty(columns) {
                    Type::Int | Type::Float | Type::Double | Type::Null => Type::Double,
                    _ => return Err("expected number in AVG".into()),
                }
            }
            _ => Type::Int,
        };
        Ok(self.result_type)
    }

    pub(super) fn apply(
        self,
        rows: &[&Row],
        output: &mut [Row],
        slot: usize,
        deferred: Option<&mut Vec<PartitionValues>>,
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
            keys.push((key, values));
        }

        let compare = |a: usize, b: usize, count: usize| {
            keys.iter()
                .take(count)
                .map(|(key, values)| key.compare(&values[a], &values[b]))
                .find(|ord| !ord.is_eq())
                .unwrap_or(Ordering::Equal)
        };
        // Stable ties use input order for ROW_NUMBER, never for peer equality.
        let mut indices: Vec<_> = (0..rows.len()).collect();
        indices.sort_by(|&a, &b| compare(a, b, keys.len()));
        let mut shared = deferred
            .filter(|_| matches!(self.result_type, Type::Text | Type::Mixed))
            .map(|columns| {
                columns.push(PartitionValues {
                    slot,
                    value_of: vec![0; rows.len()],
                    values: Vec::new(),
                });
                columns.last_mut().unwrap()
            });
        for partition in indices.chunk_by(|&a, &b| compare(a, b, self.partition_len).is_eq()) {
            match &self.function {
                Function::Aggregate(agg) => {
                    let mut state = agg.initial();
                    // Default RANGE includes the entire current peer group.
                    // Without ORDER BY the whole partition is one group.
                    for peers in partition.chunk_by(|&a, &b| compare(a, b, keys.len()).is_eq()) {
                        for &i in peers {
                            agg.update(&mut state, rows[i], self.result_type)?;
                        }
                        if let Some(column) = &mut shared {
                            if peers.first() == partition.first()
                                || column.values.last() != Some(&state)
                            {
                                column.values.push(state.clone());
                            }
                            for &i in peers {
                                column.value_of[i] = column.values.len() - 1;
                            }
                        } else {
                            if matches!(agg, Aggregate::Min(..) | Aggregate::Max(_))
                                && self.result_type == Type::Double
                            {
                                state = state.cast(Type::Double)?;
                            }
                            for &i in peers {
                                output[i][slot] = state.clone();
                            }
                        }
                    }
                }
                Function::Average(x) => {
                    let mut sum = 0.0;
                    let mut count = 0;
                    for &i in partition {
                        let value = x.eval(rows[i])?;
                        if value != Value::Null {
                            sum += value.real()?;
                            count += 1;
                        }
                    }
                    let value = if count == 0 {
                        Value::Null
                    } else {
                        Value::Real(sum / f64::from(count))
                    };
                    for &i in partition {
                        output[i][slot] = value.clone();
                    }
                }
                Function::Ranking(kind) => {
                    let mut rank = 1;
                    let mut dense = 1;
                    for (pos, &index) in partition.iter().enumerate() {
                        if pos > 0 && !compare(partition[pos - 1], index, keys.len()).is_eq() {
                            rank = pos + 1;
                            dense += 1;
                        }
                        let number = match kind {
                            Ranking::RowNumber => pos + 1,
                            Ranking::Rank => rank,
                            Ranking::DenseRank => dense,
                        };
                        output[index][slot] =
                            Value::Int(number.try_into().map_err(|_| "window rank overflow")?);
                    }
                }
            }
        }
        Ok(())
    }
}

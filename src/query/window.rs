use super::{Expr, Parser, Result, SortKey, Token, Value};
use crate::Row;
use std::cmp::Ordering;

enum Function {
    RowNumber,
    Rank,
    DenseRank,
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
                    collation: None,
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
    pub(super) fn apply(self, rows: &[&Row], output: &mut [Row], slot: usize) -> Result<()> {
        // Evaluate keys once, after WHERE. Validate before infallible sorting.
        let mut keys = Vec::new();
        for key in self.keys {
            let values = rows
                .iter()
                .map(|row| {
                    key.column
                        .eval(row)
                        .map(|v| key.collation.unwrap_or(crate::Collation::Binary).key(v))
                })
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
                .map(|(key, values)| key.compare(crate::Collation::Binary, &values[a], &values[b]))
                .find(|ord| !ord.is_eq())
                .unwrap_or(Ordering::Equal)
        };
        // Stable ties use input order for ROW_NUMBER, never for peer equality.
        let mut indices: Vec<_> = (0..rows.len()).collect();
        indices.sort_by(|&a, &b| compare(a, b, keys.len()));
        let mut start = 0;
        let mut rank = 1;
        let mut dense = 1;
        for (pos, &index) in indices.iter().enumerate() {
            if pos > 0 {
                let prev = indices[pos - 1];
                if !compare(prev, index, self.partition_len).is_eq() {
                    start = pos;
                    rank = 1;
                    dense = 1;
                } else if !compare(prev, index, keys.len()).is_eq() {
                    rank = pos - start + 1;
                    dense += 1;
                }
            }
            let number = match self.function {
                Function::RowNumber => pos - start + 1,
                Function::Rank => rank,
                Function::DenseRank => dense,
            };
            output[index][slot] =
                Value::Int(number.try_into().map_err(|_| "window rank overflow")?);
        }
        Ok(())
    }
}

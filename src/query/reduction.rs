use super::{Aggregate, Expr, Parser, Result, Token, Type, Value};

pub(crate) enum Reduction {
    Avg {
        counts: Vec<usize>,
        integer: bool,
    },
    First(usize),
    Last,
    AnyValue,
    BoolAnd,
    BoolOr,
    StringAgg {
        separator: Option<String>,
        bytes: usize,
    },
    ArgExtreme {
        key: Box<Expr>,
        max: bool,
        best: Vec<Value>,
    },
}

impl Aggregate {
    fn reduction(arg: Expr, kind: Reduction) -> Self {
        Self {
            arg,
            kind: super::AggregateKind::Reduce(kind),
            distinct: false,
        }
    }
}

impl Parser {
    pub(super) fn reduction(&mut self) -> Result<Option<Aggregate>> {
        let kind = if self.function("avg") || self.function("mean") {
            Reduction::Avg {
                counts: vec![],
                integer: false,
            }
        } else if self.function("first") || self.function("arbitrary") {
            Reduction::First(0)
        } else if self.function("last") {
            Reduction::Last
        } else if self.function("any_value") {
            Reduction::AnyValue
        } else if self.function("bool_and") {
            Reduction::BoolAnd
        } else if self.function("bool_or") {
            Reduction::BoolOr
        } else if self.function("string_agg") || self.function("group_concat") {
            let arg = self.expr(0, 0)?;
            let separator = if self.eat(Token::Comma) {
                match self.expr(0, 0)? {
                    Expr::Literal(Value::Text(s)) => Some(s),
                    Expr::Literal(Value::Null) => None,
                    _ => return Err("expected literal STRING_AGG separator".into()),
                }
            } else {
                Some(",".into())
            };
            self.expect(Token::RParen)?;
            return Ok(Some(Aggregate::reduction(
                arg,
                Reduction::StringAgg {
                    separator,
                    bytes: 0,
                },
            )));
        } else {
            let max =
                self.function("arg_max") || self.function("argmax") || self.function("max_by");
            if !max
                && !self.function("arg_min")
                && !self.function("argmin")
                && !self.function("min_by")
            {
                return Ok(None);
            }
            let arg = self.expr(0, 0)?;
            self.expect(Token::Comma)?;
            let key = Box::new(self.expr(0, 0)?);
            self.expect(Token::RParen)?;
            return Ok(Some(Aggregate::reduction(
                arg,
                Reduction::ArgExtreme {
                    key,
                    max,
                    best: vec![],
                },
            )));
        };
        let arg = self.expr(0, 0)?;
        self.expect(Token::RParen)?;
        Ok(Some(Aggregate::reduction(arg, kind)))
    }
}

impl Reduction {
    pub(super) fn bind_type(&mut self, input: Type) -> Result<Type> {
        match self {
            Self::Avg { integer, .. } => {
                *integer = input.integer();
                if *integer || matches!(input, Type::Float | Type::Double | Type::Null) {
                    Ok(Type::Double)
                } else {
                    Err("expected numeric argument".into())
                }
            }
            Self::BoolAnd | Self::BoolOr => match input {
                Type::Bool | Type::Null => Ok(Type::Bool),
                _ => Err("expected boolean argument".into()),
            },
            Self::StringAgg { .. } => Ok(Type::Text),
            _ => Ok(input),
        }
    }

    pub(super) fn update(
        &mut self,
        state: &mut Value,
        value: Value,
        row: &[Value],
        group: usize,
    ) -> Result<()> {
        match self {
            Self::First(seen) => {
                // Group indexes are allocated in encounter order. A first NULL is final.
                if group == *seen {
                    *seen += 1;
                    *state = value;
                }
            }
            Self::Last => *state = value,
            Self::ArgExtreme { key, max, best } => {
                let candidate = key.eval(row)?;
                if best.len() == group {
                    best.push(Value::Null);
                }
                let current = &mut best[group];
                let better = if *max {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Less
                };
                if value != Value::Null
                    && candidate != Value::Null
                    && (*current == Value::Null || candidate.compare(current)? == better)
                {
                    *current = candidate;
                    *state = value;
                }
            }
            _ if value == Value::Null => (),
            Self::AnyValue => {
                if *state == Value::Null {
                    *state = value;
                }
            }
            Self::Avg { counts, integer } => {
                if group >= counts.len() {
                    counts.resize(group + 1, 0);
                }
                counts[group] += 1;
                let n = value.cast(if *integer {
                    Type::HugeInt
                } else {
                    Type::Double
                })?;
                *state = if *state == Value::Null {
                    n
                } else {
                    state.clone().binary(&Token::Plus, n)?
                };
            }
            Self::BoolAnd | Self::BoolOr => {
                let Value::Bool(b) = value else {
                    return Err("expected boolean argument".into());
                };
                if *state == Value::Null || b == matches!(self, Self::BoolOr) {
                    *state = value;
                }
            }
            Self::StringAgg { separator, bytes } => {
                let Some(separator) = separator else {
                    return Ok(());
                };
                let sep = if *state == Value::Null {
                    *state = Value::Text(String::new());
                    ""
                } else {
                    separator.as_str()
                };
                let Value::Text(output) = state else {
                    unreachable!()
                };
                let text = value.to_string();
                *bytes += sep.len() + text.len();
                if *bytes > 64 * 1024 * 1024 {
                    return Err("STRING_AGG size limit".into());
                }
                output.push_str(sep);
                output.push_str(&text);
            }
        }
        Ok(())
    }
}

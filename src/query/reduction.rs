use super::{Aggregate, Expr, Parser, Result, Token, Type, Value};

pub(super) fn integer_average(sum: i128, count: usize) -> f64 {
    let magnitude = sum.unsigned_abs();
    if magnitude <= 1 << f64::MANTISSA_DIGITS {
        return sum as f64 / count as f64;
    }
    // Keep two guard bits beyond the 53-bit mantissa. The low bit records
    // any discarded fraction so only exact halfway cases round to even.
    let shift = (f64::MANTISSA_DIGITS + 2 + count.ilog2()).saturating_sub(magnitude.ilog2());
    let scaled = magnitude << shift;
    let divisor = count as u128;
    let quotient = (scaled / divisor) | u128::from(!scaled.is_multiple_of(divisor));
    (quotient as f64 / (1_u128 << shift) as f64).copysign(sum as f64)
}

pub(crate) enum Reduction {
    UnboundQuantile(Box<Expr>, super::quantile::Projection),
    ApproxQuantile(Box<super::quantile::Quantiles>),
    Avg {
        counts: Vec<usize>,
        sum_type: Type,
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
        let type_of = self.at_keyword(2, "approx_quantile")
            && self.tokens.as_slice().get(3) == Some(&Token::LParen)
            && self.function("typeof");
        if self.function("approx_quantile") {
            let arg = self.expr(0, 0)?;
            self.expect(Token::Comma)?;
            let fractions = Box::new(self.expr(0, 0)?);
            self.expect(Token::RParen)?;
            use super::quantile::Projection;
            let projection = if type_of {
                self.expect(Token::RParen)?;
                Projection::TypeOf
            } else if self.keyword("is") {
                self.require("null")?;
                Projection::IsNull
            } else {
                Projection::Value
            };
            return Ok(Some(Aggregate::reduction(
                arg,
                Reduction::UnboundQuantile(fractions, projection),
            )));
        }
        let kind = if self.function("avg") || self.function("mean") {
            Reduction::Avg {
                counts: vec![],
                sum_type: Type::Double,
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
            Self::UnboundQuantile(fractions, projection) => {
                // Parameter and session slots are populated after parsing.
                fractions.bind(&[], &[])?;
                let mut q = super::quantile::Quantiles::new(fractions.eval(&[])?, *projection)?;
                let ty = q.bind(input)?;
                *self = Self::ApproxQuantile(Box::new(q));
                Ok(ty)
            }
            Self::ApproxQuantile(q) => q.bind(input),
            Self::Avg { sum_type, .. } => {
                *sum_type = match input {
                    Type::Decimal(..) => input,
                    Type::UHugeInt | Type::Float | Type::Double | Type::Null => Type::Double,
                    ty if ty.integer() => Type::HugeInt,
                    _ => return Err("expected numeric argument".into()),
                };
                Ok(Type::Double)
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
            Self::UnboundQuantile(..) => unreachable!(),
            Self::ApproxQuantile(q) => q.add(group, value)?,
            Self::AnyValue => {
                if *state == Value::Null {
                    *state = value;
                }
            }
            Self::Avg { counts, sum_type } => {
                if group >= counts.len() {
                    counts.resize(group + 1, 0);
                }
                counts[group] += 1;
                if let Value::Decimal(total) = state {
                    total.coefficient += value.scaled(total.scale)?;
                    return Ok(());
                }
                let n = value.cast(*sum_type)?;
                *state = if *state == Value::Null {
                    n
                } else {
                    state.binary(&Token::Plus, &n)?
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

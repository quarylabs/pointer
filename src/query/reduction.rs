use super::{Aggregate, Expr, Parser, Result, Token, Type, Value};
use num_bigint::BigInt;
use num_traits::Signed;

fn compare_float<T: num_traits::Float>(a: &T, b: &T) -> std::cmp::Ordering {
    a.partial_cmp(b)
        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

fn median<T: Clone>(
    values: &mut [T],
    compare: impl Fn(&T, &T) -> std::cmp::Ordering,
    midpoint: impl Fn(&T, &T) -> T,
) -> T {
    let n = values.len();
    let (lower, upper, _) = values.select_nth_unstable_by(n / 2, &compare);
    if n.is_multiple_of(2) {
        midpoint(lower.iter().max_by(|a, b| compare(a, b)).unwrap(), upper)
    } else {
        upper.clone()
    }
}

pub(crate) enum Mad {
    Decimal {
        width: u32,
        scale: u32,
        groups: Vec<Vec<BigInt>>,
    },
    Float(Vec<Vec<f32>>),
    Double(Vec<Vec<f64>>),
}

impl Mad {
    fn push(&mut self, group: usize, value: Value) -> Result<()> {
        fn append<T>(groups: &mut Vec<Vec<T>>, group: usize, value: T) {
            if group >= groups.len() {
                groups.resize_with(group + 1, Vec::new);
            }
            groups[group].push(value);
        }
        match self {
            Self::Decimal { scale, groups, .. } => append(groups, group, value.scaled(*scale)?),
            Self::Float(groups) => append(groups, group, value.real()? as f32),
            Self::Double(groups) => append(groups, group, value.real()?),
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, group: usize) -> Option<Value> {
        fn deviation<T: Clone>(
            groups: &mut [Vec<T>],
            group: usize,
            compare: impl Fn(&T, &T) -> std::cmp::Ordering,
            midpoint: impl Fn(&T, &T) -> T,
            distance: impl Fn(&T, &T) -> T,
        ) -> Option<T> {
            let values = groups.get_mut(group).filter(|v| !v.is_empty())?;
            let center = median(values, &compare, &midpoint);
            for x in &mut *values {
                *x = distance(x, &center);
            }
            Some(median(values, compare, midpoint))
        }

        match self {
            Self::Decimal {
                width,
                scale,
                groups,
            } => {
                // Wide decimals truncate the offset, not the interpolated value.
                // Opposite extrema can have a distance larger than HUGEINT.
                let coefficient = deviation(
                    groups,
                    group,
                    BigInt::cmp,
                    |lo, hi| {
                        if *width > 18 {
                            lo + (hi - lo) / 2
                        } else {
                            (lo + hi) / 2
                        }
                    },
                    |x, center| (x - center).abs(),
                )?;
                Some(Value::Decimal(Box::new(crate::Decimal {
                    coefficient,
                    width: *width,
                    scale: *scale,
                })))
            }
            Self::Float(groups) => deviation(
                groups,
                group,
                compare_float,
                |lo, hi| (f64::from(*lo) + (f64::from(*hi) - f64::from(*lo)) * 0.5) as f32,
                |x, center| (x - center).abs(),
            )
            .map(Value::Float),
            Self::Double(groups) => deviation(
                groups,
                group,
                compare_float,
                |lo, hi| lo * 0.5 + hi * 0.5,
                |x, center| (x - center).abs(),
            )
            .map(Value::Real),
        }
    }
}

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
    Mad(Mad),
    Avg {
        counts: Vec<usize>,
        sum_type: Type,
    },
    Positional(Box<Position>),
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

#[derive(Clone, Copy, PartialEq)]
enum Endpoint {
    First,
    Last,
    AnyValue,
}

pub(crate) struct Position {
    endpoint: Endpoint,
    pub(super) keys: Vec<super::SortKey<(Expr, Type)>>,
    pub(super) filter: Option<Expr>,
    best: Vec<Option<Vec<Value>>>,
}

impl Position {
    fn update(
        &mut self,
        state: &mut Value,
        value: Value,
        row: &[Value],
        group: usize,
    ) -> Result<()> {
        let candidate = self
            .keys
            .iter()
            .map(|key| key.column.0.eval(row)?.cast(key.column.1))
            .collect::<Result<Vec<_>>>()?;
        if let Some(filter) = &self.filter
            && !filter.matches_filter(row, true)?
        {
            return Ok(());
        }
        if self.endpoint == Endpoint::AnyValue && value == Value::Null {
            return Ok(());
        }
        if group >= self.best.len() {
            self.best.resize_with(group + 1, || None);
        }
        let last = self.endpoint == Endpoint::Last;
        if let Some(best) = &self.best[group] {
            // Ordered endpoints keep the first tie, like arg_min_null/arg_max_null.
            let order = self
                .keys
                .iter()
                .enumerate()
                .map(|(i, key)| key.compare_as(&candidate[i], &best[i], key.column.1))
                .find(|order| !order.is_eq());
            let better = match order {
                Some(order) => order.is_gt() == last,
                None => last && self.keys.is_empty(),
            };
            if !better {
                return Ok(());
            }
        }
        self.best[group] = Some(candidate);
        *state = value;
        Ok(())
    }
}

impl Parser {
    fn positional(&mut self, endpoint: Endpoint) -> Result<Option<Aggregate>> {
        let arg = self.expr(0, 0)?;
        let mut keys = vec![];
        if self.keyword("order") {
            self.require("by")?;
            loop {
                let expr = self.expr(0, 0)?;
                keys.push(self.sort_key((expr, Type::Null))?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        self.expect(Token::RParen)?;
        let filter = if self.function("filter") {
            self.keyword("where");
            let predicate = self.expr(0, 0)?;
            self.expect(Token::RParen)?;
            Some(predicate)
        } else {
            None
        };
        Ok(Some(Aggregate::reduction(
            arg,
            Reduction::Positional(Box::new(Position {
                endpoint,
                keys,
                filter,
                best: vec![],
            })),
        )))
    }
    pub(super) fn reduction(&mut self) -> Result<Option<Aggregate>> {
        let kind = if self.function("avg") || self.function("mean") {
            Reduction::Avg {
                counts: vec![],
                sum_type: Type::Double,
            }
        } else if self.function("mad") {
            Reduction::Mad(Mad::Double(vec![]))
        } else if self.function("first") || self.function("arbitrary") {
            return self.positional(Endpoint::First);
        } else if self.function("last") {
            return self.positional(Endpoint::Last);
        } else if self.function("any_value") {
            return self.positional(Endpoint::AnyValue);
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
            Self::Mad(mad) => match input {
                Type::Decimal(width, scale) => {
                    *mad = Mad::Decimal {
                        width,
                        scale,
                        groups: vec![],
                    };
                    Ok(input)
                }
                Type::Float => {
                    *mad = Mad::Float(vec![]);
                    Ok(input)
                }
                Type::Double | Type::BigNum | Type::Null => Ok(Type::Double),
                ty if ty.integer() => Ok(Type::Double),
                _ => Err("expected numeric argument".into()),
            },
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
            Self::Positional(position) => position.update(state, value, row, group)?,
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
            Self::Mad(mad) => mad.push(group, value)?,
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

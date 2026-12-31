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

#[derive(Clone, Default)]
pub(crate) struct Sample {
    count: usize,
    mean: f64,
    m2: f64,
}

impl Sample {
    fn add(&mut self, x: f64) {
        // Welford's recurrence, in DuckDB's STDDevBaseOperation order.
        self.count += 1;
        let delta = x - self.mean;
        self.mean += delta / self.count as f64;
        self.m2 += (x - self.mean) * delta;
    }

    pub(super) fn stddev(&self) -> Value {
        if self.count < 2 {
            Value::Null
        } else {
            Value::Real((self.m2 / (self.count - 1) as f64).sqrt())
        }
    }
}

#[derive(Clone)]
pub(crate) enum Reduction {
    StddevSamp(Vec<Sample>),
    Avg {
        counts: Vec<usize>,
        integer: bool,
        order: Option<Box<AverageOrder>>,
    },
    WeightedAvg {
        weight: Box<Expr>,
        denominator: Option<Box<(Expr, Expr)>>,
        totals: Vec<Value>,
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
            filter: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Endpoint {
    First,
    Last,
    AnyValue,
}

#[derive(Clone)]
struct AggregateKeys(Vec<super::SortKey<(Expr, Type)>>);

impl AggregateKeys {
    fn bind(&mut self, names: &[crate::Binding], columns: &[Type]) -> Result<()> {
        for key in &mut self.0 {
            let (expr, ty) = &mut key.column;
            expr.bind_scope(names, &mut [], 0, columns.len(), columns)?;
            *ty = expr.ty(columns);
            if *ty == Type::Mixed {
                return Err("invalid aggregate order key type".into());
            }
        }
        Ok(())
    }

    fn initialize_random(&self) {
        for key in &self.0 {
            key.column.0.initialize_random();
        }
    }

    fn evaluate(&self, row: &[Value]) -> Result<Vec<Value>> {
        self.0
            .iter()
            .map(|key| key.column.0.eval(row)?.cast(key.column.1))
            .collect()
    }

    fn compare(&self, a: &[Value], b: &[Value]) -> std::cmp::Ordering {
        self.0
            .iter()
            .enumerate()
            .map(|(i, key)| key.compare_as(&a[i], &b[i], key.column.1))
            .find(|order| !order.is_eq())
            .unwrap_or(std::cmp::Ordering::Equal)
    }
}

#[derive(Clone)]
pub(crate) struct AverageOrder {
    pub(super) filter: Option<Expr>,
    keys: AggregateKeys,
    groups: Vec<Vec<(Vec<Value>, Value)>>,
}

impl AverageOrder {
    pub(super) fn sum(&mut self, group: usize, integer: bool) -> Result<Value> {
        let Some(rows) = self.groups.get_mut(group) else {
            return Ok(Value::Null);
        };
        rows.sort_by(|a, b| self.keys.compare(&a.0, &b.0));
        let mut sum = Value::Null;
        for (_, value) in rows.drain(..) {
            accumulate(&mut sum, integer, value)?;
        }
        Ok(sum)
    }
}

#[derive(Clone)]
pub(crate) struct Position {
    endpoint: Endpoint,
    keys: AggregateKeys,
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
        let candidate = self.keys.evaluate(row)?;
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
            let order = self.keys.compare(&candidate, best);
            let better = if order.is_eq() {
                last && self.keys.0.is_empty()
            } else {
                order.is_gt() == last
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
    fn aggregate_keys(&mut self) -> Result<AggregateKeys> {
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
        Ok(AggregateKeys(keys))
    }

    fn positional(&mut self, endpoint: Endpoint) -> Result<Option<Aggregate>> {
        let arg = self.expr(0, 0)?;
        let keys = self.aggregate_keys()?;
        Ok(Some(Aggregate::reduction(
            arg,
            Reduction::Positional(Box::new(Position {
                endpoint,
                keys,
                filter: None,
                best: vec![],
            })),
        )))
    }
    fn weighted_args(&mut self) -> Result<(Expr, Expr)> {
        let value = self.expr(0, 0)?;
        self.expect(Token::Comma)?;
        let weight = self.expr(0, 0)?;
        self.expect(Token::RParen)?;
        Ok((value, weight))
    }

    // The macro references each argument twice. Reparse volatile arguments so
    // even nested scalar queries have independent result cells and streams.
    fn weighted_average(&mut self) -> Result<Aggregate> {
        let mut depth = 0;
        let mut volatile = false;
        let mut expansion = None;
        for (i, token) in self.tokens.as_slice().iter().enumerate() {
            match token {
                Token::LParen => depth += 1,
                Token::RParen if depth == 0 => {
                    if volatile {
                        // Bound the total expansion of nested macro calls.
                        self.expanded_tokens += i + 1;
                        if self.expanded_tokens > 65536 {
                            return Err("macro expansion limit".into());
                        }
                        expansion = Some(self.tokens.as_slice()[..=i].to_vec());
                    }
                    break;
                }
                Token::RParen => depth -= 1,
                Token::Word(_)
                    if matches!(self.tokens.as_slice().get(i + 1), Some(Token::LParen))
                        && (self.at_keyword(i, "random") || self.at_keyword(i, "setseed")) =>
                {
                    volatile = true;
                }
                _ => {}
            }
        }
        let start = self.inputs.len();
        let position = self.parameters.as_ref().map(|p| p.highest_position);
        let (arg, weight) = self.weighted_args()?;
        let denominator = if let Some(tokens) = expansion {
            // Reuse positional parameter slots, including anonymous placeholders.
            if let (Some(params), Some(position)) = (&mut self.parameters, position) {
                params.highest_position = position;
            }
            let rest = std::mem::replace(&mut self.tokens, tokens.into_iter());
            let args = self.weighted_args()?;
            self.tokens = rest;
            // DuckDB executes the outermost scalar input before the innermost.
            let inputs = &mut self.inputs[start..];
            if inputs.len() > 1 {
                inputs.swap(0, inputs.len() - 1);
            }
            Some(Box::new(args))
        } else {
            None
        };
        Ok(Aggregate::reduction(
            arg,
            Reduction::WeightedAvg {
                weight: Box::new(weight),
                denominator,
                totals: vec![],
            },
        ))
    }

    pub(super) fn reduction(&mut self) -> Result<Option<Aggregate>> {
        if self.function("weighted_avg") || self.function("wavg") {
            return self.weighted_average().map(Some);
        }
        let kind = if self.function("avg") || self.function("mean") {
            let arg = self.expr(0, 0)?;
            let keys = self.aggregate_keys()?;
            let order = (!keys.0.is_empty()).then(|| {
                Box::new(AverageOrder {
                    filter: None,
                    keys,
                    groups: vec![],
                })
            });
            return Ok(Some(Aggregate::reduction(
                arg,
                Reduction::Avg {
                    counts: vec![],
                    integer: false,
                    order,
                },
            )));
        } else if self.function("stddev_samp") {
            Reduction::StddevSamp(vec![])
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
    pub(super) fn initialize_random(&self) {
        match self {
            Self::Positional(position) => {
                if let Some(predicate) = &position.filter {
                    predicate.initialize_random();
                }
                position.keys.initialize_random();
            }
            Self::Avg {
                order: Some(order), ..
            } => {
                order.keys.initialize_random();
                if let Some(predicate) = &order.filter {
                    predicate.initialize_random();
                }
            }
            Self::ArgExtreme { key, .. } => key.initialize_random(),
            Self::WeightedAvg {
                weight,
                denominator,
                ..
            } => {
                weight.initialize_random();
                if let Some(args) = denominator {
                    args.0.initialize_random();
                    args.1.initialize_random();
                }
            }
            _ => (),
        }
    }

    pub(super) fn bind_inputs(&mut self, names: &[crate::Binding], columns: &[Type]) -> Result<()> {
        let bind_input =
            |expr: &mut Expr| expr.bind_scope(names, &mut [], 0, columns.len(), columns);
        match self {
            Self::WeightedAvg {
                weight,
                denominator,
                ..
            } => {
                bind_input(weight)?;
                check_numeric(weight.ty(columns))?;
                if let Some(args) = denominator {
                    bind_input(&mut args.0)?;
                    bind_input(&mut args.1)?;
                }
            }
            Self::Positional(position) => {
                if let Some(predicate) = &mut position.filter {
                    bind_input(predicate)?;
                }
                position.keys.bind(names, columns)?;
            }
            Self::Avg {
                order: Some(order), ..
            } => {
                order.keys.bind(names, columns)?;
                if let Some(predicate) = &mut order.filter {
                    bind_input(predicate)?;
                }
                for key in &order.keys.0 {
                    let (expr, ty) = &key.column;
                    if *ty == Type::TextList {
                        return Err("invalid aggregate order key type".into());
                    }
                    if let Expr::Literal(value) = expr
                        && value.integer().is_none()
                    {
                        return Err("ORDER BY non-integer literal has no effect".into());
                    }
                }
            }
            Self::ArgExtreme { key, .. } => bind_input(key)?,
            _ => (),
        }
        Ok(())
    }

    pub(super) fn bind_type(&mut self, input: Type) -> Result<Type> {
        match self {
            Self::WeightedAvg { .. } | Self::StddevSamp(_) => {
                check_numeric(input)?;
                Ok(Type::Double)
            }
            Self::Avg { integer, .. } => {
                *integer = input.integer();
                check_numeric(input)?;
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
                if group >= best.len() {
                    best.resize(group + 1, Value::Null);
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
            Self::WeightedAvg {
                weight,
                denominator,
                totals,
            } => {
                if denominator.is_none() && value == Value::Null {
                    return Ok(());
                }
                if group >= totals.len() {
                    totals.resize(group + 1, Value::Null);
                }
                let w = weight.eval(row)?;
                if value != Value::Null && w != Value::Null {
                    let product = value.binary(&Token::Mul, &w)?;
                    accumulate(state, product.ty().integer(), product)?;
                }
                let total_weight = match denominator {
                    Some(args) if args.0.eval(row)? != Value::Null => args.1.eval(row)?,
                    Some(_) => Value::Int(0),
                    None => w,
                };
                if total_weight != Value::Null {
                    accumulate(
                        &mut totals[group],
                        total_weight.ty().integer(),
                        total_weight,
                    )?;
                }
            }
            Self::Avg {
                counts,
                integer,
                order,
            } => {
                if let Some(order) = order {
                    let keys = order.keys.evaluate(row)?;
                    if let Some(predicate) = &order.filter
                        && !predicate.matches_filter(row, true)?
                    {
                        return Ok(());
                    }
                    if value == Value::Null {
                        return Ok(());
                    }
                    if group >= order.groups.len() {
                        order.groups.resize_with(group + 1, Vec::new);
                    }
                    order.groups[group].push((keys, value));
                } else if value == Value::Null {
                    return Ok(());
                } else {
                    accumulate(state, *integer, value)?;
                }
                if group >= counts.len() {
                    counts.resize(group + 1, 0);
                }
                counts[group] += 1;
            }
            _ if value == Value::Null => (),
            Self::StddevSamp(samples) => {
                if group >= samples.len() {
                    samples.resize_with(group + 1, Sample::default);
                }
                samples[group].add(value.real()?);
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

pub(super) fn check_numeric(ty: Type) -> Result<()> {
    if ty.integer() || matches!(ty, Type::Float | Type::Double | Type::Null) {
        Ok(())
    } else {
        Err("expected numeric argument".into())
    }
}

fn accumulate(sum: &mut Value, integer: bool, value: Value) -> Result<()> {
    let n = value.cast(if integer { Type::HugeInt } else { Type::Double })?;
    *sum = if *sum == Value::Null {
        n
    } else {
        sum.binary(&Token::Plus, &n)?
    };
    Ok(())
}

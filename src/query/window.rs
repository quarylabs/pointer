use super::{Expr, Parser, Result, SortKey, Token, Value};
use crate::{Binding, Row, Type};
use std::cmp::Ordering;

#[derive(Clone)]
pub(crate) struct Qualify {
    predicate: Predicate,
    pub(super) windows: Vec<Window>,
}

// Keep alias evaluation behind the same short-circuit as matches_filter.
#[derive(Clone)]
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
                expr.initialize_random();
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
        // Disable capture inside OVER: window functions cannot be nested.
        let Some(mut windows) = self.qualify_windows.take() else {
            return Ok(None);
        };
        let slot = self.window_function()?.map(|window| {
            windows.push(window);
            windows.len() - 1
        });
        self.qualify_windows = Some(windows);
        Ok(slot)
    }
}

fn independent_output(expr: &Expr) -> bool {
    match expr {
        Expr::Scalar(_) => true,
        Expr::Cast(x, _) | Expr::Neg(x) | Expr::Abs(x) => independent_output(x),
        Expr::Binary(l, _, r) => independent_output(l) && independent_output(r),
        _ => expr.depends_only_on(crate::Dependency::Constant),
    }
}

impl Qualify {
    // The first unpartitioned row number is always 1 on nonempty input.
    // Its order keys must bind but need not be evaluated when no row data escapes.
    pub(super) fn only_first_rank(&self, items: &[super::Item], source: &super::Source) -> bool {
        use super::{Item, Relation, Term};
        let mut outputs = items
            .iter()
            .filter(|item| !matches!(item, Item::Expression(x, _) if independent_output(x)));
        let Some(Item::Window(window, Some(alias))) = outputs.next() else {
            return false;
        };
        if outputs.next().is_some() {
            return false;
        };
        let Relation::Derived(query) = &source.relation else {
            return false;
        };
        let [Term::Select { items, .. }] = query.terms.as_slice() else {
            return false;
        };
        if query
            .inputs
            .iter()
            .any(|input| input.projected.is_some() && input.is_membership())
            || !matches!(window.function, Function::RowNumber)
            || window.partition_len != 0
            || !window
                .keys
                .iter()
                .all(|key| matches!(key.column, Expr::Column(..)))
        {
            return false;
        }
        let Predicate::Leaf(expr @ Expr::Binary(l, op, r), _) = &self.predicate else {
            return false;
        };
        for (i, item) in items.iter().enumerate() {
            if matches!(item, Item::Star | Item::QualifiedStar(_)) {
                return false;
            }
            let Some(name) = source
                .columns
                .get(i)
                .map(String::as_str)
                .or_else(|| item.alias())
            else {
                return false;
            };
            if name.eq_ignore_ascii_case(alias) {
                // A source column shadows the window alias. Skip its order keys
                // only when that column proves no row can survive QUALIFY.
                return source.constant_filter(expr) == Some(false);
            }
        }
        let rank =
            |x: &Expr| matches!(x, Expr::Column(None, name) if name.eq_ignore_ascii_case(alias));
        let one = |x: &Expr| matches!(x, Expr::Literal(Value::Int(1)));
        (rank(l) && one(r) && matches!(op, Token::Eq | Token::LtEq))
            || (rank(r) && one(l) && matches!(op, Token::Eq | Token::GtEq))
    }

    pub(super) fn bind(
        &mut self,
        names: &[crate::Binding],
        aliases: &mut [super::SelectAlias],
        columns: &[crate::Type],
        types: &[crate::Type],
    ) -> Result<()> {
        let mut scope = Vec::new();
        for window in &mut self.windows {
            scope.push(window.bind(names, columns)?);
        }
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
        window_slots: &[usize],
        project: impl Fn(&[Value]) -> Result<Row>,
    ) -> Result<()> {
        // Predicate slots: unprojected windows, source columns, then SELECT aliases.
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
                    if !window_slots.contains(&slot) {
                        scope[offset + slot] = exprs[slot].eval(row)?;
                    }
                }
                predicate.matches_filter(&scope, false)
            })? {
                continue;
            }
            let mut values = project(row)?;
            for &slot in window_slots {
                values[slot] = output[i][slot].clone();
            }
            output[kept] = values;
            kept += 1;
        }
        output.truncate(kept);
        Ok(())
    }
}

#[derive(Clone)]
enum Function {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    Lead(Box<Lead>),
}

#[derive(Clone)]
struct Lead {
    value: Expr,
    offset: Expr,
    default: Expr,
}

#[derive(Clone)]
pub(crate) struct Window {
    function: Function,
    keys: Vec<SortKey<Expr>>,
    partition_len: usize,
}

impl Parser {
    pub(super) fn window_function(&mut self) -> Result<Option<Window>> {
        let function = if self.function("row_number") {
            Function::RowNumber
        } else if self.function("rank") {
            Function::Rank
        } else if self.function("dense_rank") {
            Function::DenseRank
        } else if self.function("lead") {
            let value = self.expr(0, 0)?;
            let offset = if self.eat(Token::Comma) {
                self.expr(0, 0)?
            } else {
                Expr::Literal(Value::Int(1))
            };
            let default = if self.eat(Token::Comma) {
                self.expr(0, 0)?
            } else {
                Expr::Literal(Value::Null)
            };
            Function::Lead(Box::new(Lead {
                value,
                offset,
                default,
            }))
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

enum WindowKey {
    Slot(usize),
    Computed(Vec<Value>),
}

impl WindowKey {
    fn evaluate(expr: &Expr, rows: &[&Row]) -> Result<Self> {
        if let Expr::Slot(i) = expr {
            // The scan owns these values for the lifetime of the window.
            return Ok(Self::Slot(*i));
        }
        let mut values = Vec::new();
        values
            .try_reserve_exact(rows.len())
            .map_err(|_| "not enough memory for window keys")?;
        for row in rows {
            values.push(expr.eval(row)?);
        }
        Ok(Self::Computed(values))
    }

    fn at<'a>(&'a self, rows: &[&'a Row], i: usize) -> &'a Value {
        match self {
            Self::Slot(slot) => &rows[i][*slot],
            Self::Computed(values) => &values[i],
        }
    }
}

impl Window {
    pub(super) fn bind(&mut self, names: &[Binding], columns: &[Type]) -> Result<Type> {
        for key in &mut self.keys {
            key.column.bind(names, columns)?;
        }
        if let Function::Lead(lead) = &mut self.function {
            lead.value.bind(names, columns)?;
            lead.offset.bind(names, columns)?;
            lead.default.bind(names, columns)?;
            return Ok(lead.value.ty(columns));
        }
        Ok(if matches!(self.function, Function::PercentRank) {
            Type::Double
        } else {
            Type::Int
        })
    }

    pub(super) fn is_lead(&self) -> bool {
        matches!(self.function, Function::Lead(_))
    }

    pub(super) fn simple_lead(&self) -> Option<(&str, i64)> {
        if self.keys.is_empty()
            && let Function::Lead(lead) = &self.function
            && let Expr::Column(None, column) = &lead.value
            && let Expr::Literal(offset) = &lead.offset
            && matches!(lead.default, Expr::Literal(Value::Null))
        {
            return Some((column, offset.integer()?.try_into().ok()?));
        }
        None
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
            let ty = key.column.ty(columns);
            let values = WindowKey::evaluate(&key.column, rows)?;
            let mut sample = None;
            for i in 0..rows.len() {
                let value = values.at(rows, i);
                if *value != Value::Null {
                    value.compare(sample.get_or_insert(value))?;
                }
            }
            keys.push((key, values, ty));
        }

        let compare = |a: usize, b: usize, count: usize| {
            keys.iter()
                .take(count)
                .map(|(key, values, ty)| {
                    key.compare_as(values.at(rows, a), values.at(rows, b), *ty)
                })
                .find(|ord| !ord.is_eq())
                .unwrap_or(Ordering::Equal)
        };
        // Input order breaks ties for ROW_NUMBER and LEAD, not peer equality.
        let mut indices = Vec::new();
        indices
            .try_reserve_exact(rows.len())
            .map_err(|_| "not enough memory for window order")?;
        indices.extend(0..rows.len());
        indices.sort_unstable_by(|&a, &b| compare(a, b, keys.len()).then_with(|| a.cmp(&b)));
        if let Function::Lead(lead) = self.function {
            let ty = lead.value.ty(columns);
            let values = WindowKey::evaluate(&lead.value, rows)?;
            for partition in indices.chunk_by(|&a, &b| compare(a, b, self.partition_len).is_eq()) {
                for (pos, &index) in partition.iter().enumerate() {
                    let offset = lead.offset.eval(rows[index])?.cast(Type::BigInt)?;
                    let default = match lead.default.eval(rows[index])? {
                        value
                            if ty == Type::Bool
                                && (value.ty().integer()
                                    || matches!(value.ty(), Type::Float | Type::Double)) =>
                        {
                            Value::Bool(value.real()? != 0.0)
                        }
                        value => super::membership::coerce(value, ty)?,
                    };
                    output[index][slot] = match offset {
                        Value::BigInt(n) => shifted(pos, n)
                            .and_then(|target| partition.get(target))
                            .map_or(default, |&target| values.at(rows, target).clone()),
                        _ => Value::Null,
                    };
                }
            }
            return Ok(());
        }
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
                    Function::Lead(_) => unreachable!(),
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

pub(super) fn shifted(position: usize, offset: i64) -> Option<usize> {
    usize::try_from(position as i128 + i128::from(offset)).ok()
}

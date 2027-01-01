use super::{
    Aggregate, AggregateKind, Expr, Item, Parser, Reduction, Result, SortKey, Token, Type, Value,
};
use crate::Row;
use std::cmp::Ordering;

// Keep one owned extremum per partition until QUALIFY decides which rows survive.
pub(super) struct PartitionValues {
    slot: usize,
    partition_of: Vec<usize>,
    values: Vec<Value>,
}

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
    fn uses_alias(&self, slot: usize) -> bool {
        match self {
            Self::And(l, r) | Self::Or(l, r) => l.uses_alias(slot) || r.uses_alias(slot),
            Self::Leaf(_, slots) => slots.contains(&slot),
        }
    }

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

fn independent_output(expr: &Expr) -> bool {
    match expr {
        Expr::Scalar(_) => true,
        Expr::Cast(x, _) | Expr::Neg(x) | Expr::Abs(x) => independent_output(x),
        Expr::Binary(l, _, r) => independent_output(l) && independent_output(r),
        _ => expr.depends_only_on(crate::Dependency::Constant),
    }
}

impl Qualify {
    pub(super) fn uses_alias(&self, slot: usize) -> bool {
        self.predicate.uses_alias(slot)
    }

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
            || !matches!(window.function, Function::Ranking(Ranking::RowNumber))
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
        deferred: &[PartitionValues],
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
            for column in deferred {
                let target = if column.slot < exprs.len() {
                    offset + column.slot
                } else {
                    column.slot - exprs.len()
                };
                scope[target] = column.values[column.partition_of[i]].clone();
            }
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
                values[slot] = std::mem::replace(&mut scope[offset + slot], Value::Null);
            }
            output[kept] = values;
            kept += 1;
        }
        output.truncate(kept);
        Ok(())
    }
}

#[derive(Clone)]
enum Ranking {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
}

#[derive(Clone)]
enum Function {
    Ranking(Ranking),
    Aggregate(Aggregate),
}

#[derive(Clone)]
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
                Function::Aggregate(agg) => Ok(Some(Item::Aggregate(agg, self.alias()?))),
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
        } else if self.function("percent_rank") {
            Function::Ranking(Ranking::PercentRank)
        } else {
            let Some(mut agg) = self.aggregate()? else {
                return Ok(None);
            };
            if self.function("filter") {
                self.keyword("where");
                let predicate = self.expr(0, 0)?;
                if let AggregateKind::Reduce(Reduction::Positional(position)) = &mut agg.kind {
                    position.filter = Some(predicate);
                } else {
                    agg.filter = Some(Box::new(predicate));
                }
                self.expect(Token::RParen)?;
            }
            return Ok(Some(Function::Aggregate(agg)));
        };
        self.expect(Token::RParen)?;
        Ok(Some(function))
    }

    fn over(&mut self, function: Function) -> Result<Window> {
        self.require("over")?;
        self.window_spec(function)
    }

    fn window_spec(&mut self, function: Function) -> Result<Window> {
        if let Function::Aggregate(agg) = &function
            && (agg.distinct
                || !matches!(
                    agg.kind,
                    AggregateKind::Count
                        | AggregateKind::Sum
                        | AggregateKind::Min
                        | AggregateKind::Max
                        | AggregateKind::Reduce(Reduction::Avg { .. })
                ))
        {
            return Err("unsupported window aggregate".into());
        }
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
        if !matches!(function, Function::Ranking(_)) && self.peek() != &Token::RParen {
            return Err(
                "aggregate windows support only whole partitions without ORDER BY or frames".into(),
            );
        }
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
        Ok(Window {
            result_type: Type::Null,
            function,
            keys,
            partition_len,
        })
    }
}

enum WindowKey {
    Slot(usize),
    Computed(Vec<Value>),
}

impl WindowKey {
    fn at<'a>(&'a self, rows: &[&'a Row], i: usize) -> &'a Value {
        match self {
            Self::Slot(slot) => &rows[i][*slot],
            Self::Computed(values) => &values[i],
        }
    }
}

impl Window {
    pub(super) fn bind(&mut self, names: &[crate::Binding], columns: &[Type]) -> Result<Type> {
        for key in &mut self.keys {
            key.column.bind(names, columns)?;
        }
        self.result_type = match &mut self.function {
            Function::Aggregate(agg) => {
                agg.arg.bind(names, columns)?;
                if let Some(predicate) = &mut agg.filter {
                    predicate.bind(names, columns)?;
                }
                agg.bind_type(agg.arg.ty(columns))?
            }
            Function::Ranking(Ranking::PercentRank) => Type::Double,
            Function::Ranking(_) => Type::Int,
        };
        Ok(self.result_type)
    }

    pub(super) fn apply(
        mut self,
        rows: &[&Row],
        output: &mut [Row],
        slot: usize,
        columns: &[Type],
        deferred: Option<&mut Vec<PartitionValues>>,
    ) -> Result<()> {
        // Evaluate keys once, after WHERE. Validate before infallible sorting.
        let mut keys = Vec::new();
        for key in self.keys {
            let ty = key.column.ty(columns);
            let values = if let Expr::Slot(i) = &key.column {
                // The scan already owns these values for the lifetime of the window.
                WindowKey::Slot(*i)
            } else {
                let mut values = Vec::new();
                values
                    .try_reserve_exact(rows.len())
                    .map_err(|_| "not enough memory for window keys")?;
                for row in rows {
                    values.push(key.column.eval(row)?);
                }
                WindowKey::Computed(values)
            };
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
        // Stable ties use input order for ROW_NUMBER, never for peer equality.
        let mut indices = Vec::new();
        indices
            .try_reserve_exact(rows.len())
            .map_err(|_| "not enough memory for window order")?;
        indices.extend(0..rows.len());
        indices.sort_unstable_by(|&a, &b| compare(a, b, keys.len()).then_with(|| a.cmp(&b)));
        let mut shared = deferred
            .filter(|_| matches!(self.result_type, Type::Text | Type::TextList | Type::Mixed))
            .map(|columns| {
                columns.push(PartitionValues {
                    slot,
                    partition_of: vec![0; rows.len()],
                    values: Vec::new(),
                });
                columns.last_mut().unwrap()
            });
        for (group, partition) in indices
            .chunk_by(|&a, &b| compare(a, b, self.partition_len).is_eq())
            .enumerate()
        {
            let value = match &mut self.function {
                Function::Aggregate(agg) => {
                    let mut state = agg.initial();
                    for &i in partition {
                        let value = agg.arg.eval(rows[i])?;
                        if let Some(predicate) = &agg.filter
                            && !predicate.matches_filter(rows[i], true)?
                        {
                            continue;
                        }
                        if value != Value::Null {
                            agg.update(&mut state, value, self.result_type, rows[i], group)?;
                        }
                    }
                    if let AggregateKind::Reduce(Reduction::Avg { counts, .. }) = &agg.kind {
                        super::reduction::average(state, counts, group)
                    } else if self.result_type == Type::Double {
                        state.cast(Type::Double)?
                    } else {
                        state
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
                            Ranking::PercentRank => {
                                output[index][slot] = Value::Real(if partition.len() == 1 {
                                    0.0
                                } else {
                                    (rank - 1) as f64 / (partition.len() - 1) as f64
                                });
                                continue;
                            }
                        };
                        output[index][slot] =
                            Value::Int(number.try_into().map_err(|_| "window rank overflow")?);
                    }
                    continue;
                }
            };
            if let Some(column) = &mut shared {
                for &i in partition {
                    column.partition_of[i] = column.values.len();
                }
                column.values.push(value);
            } else {
                for &i in partition {
                    output[i][slot] = value.clone();
                }
            }
        }
        Ok(())
    }
}

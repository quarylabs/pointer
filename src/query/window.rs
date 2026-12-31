use super::{Expr, Parser, Result, SortKey, Token, Type, Value};
use crate::Row;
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

fn independent_output(expr: &Expr) -> bool {
    match expr {
        Expr::Scalar(_) => true,
        Expr::Cast(x, _) | Expr::Neg(x) | Expr::Abs(x) => independent_output(x),
        Expr::Binary(l, _, r) => independent_output(l) && independent_output(r),
        _ => expr.depends_only_on(crate::Dependency::Constant),
    }
}

impl Qualify {
    pub(super) fn from_filter(expr: Expr) -> Box<Self> {
        Box::new(Self {
            predicate: Predicate::new(expr),
            windows: vec![],
        })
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
        &self,
        input: &mut Vec<&Row>,
        output: &mut Vec<Row>,
        exprs: &[Expr],
        ranks: &[usize],
        project: Option<impl Fn(&[Value]) -> Result<Row>>,
        vector_ends: &mut [usize],
    ) -> Result<()> {
        // Predicate slots: unprojected ranks, source columns, then SELECT aliases.
        let mut scope = Vec::new();
        let mut kept = 0;
        // QUALIFY compacts each vector without combining it with the following one.
        let mut ends = vector_ends.iter_mut().peekable();
        for i in 0..input.len() {
            while let Some(end) = ends.next_if(|end| **end == i) {
                *end = kept;
            }
            let row = input[i];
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
            if let Some(project) = &project {
                let mut values = project(row)?;
                for &slot in ranks {
                    values[slot] = output[i][slot].clone();
                }
                output[kept] = values;
            } else {
                input[kept] = row;
                output.swap(kept, i);
            }
            kept += 1;
        }
        for end in ends {
            *end = kept;
        }
        input.truncate(kept);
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
}

#[derive(Clone)]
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
    pub(super) fn globally_ordered(&self) -> bool {
        self.partition_len == 0 && !self.keys.is_empty()
    }

    pub(super) fn ty(&self) -> Type {
        match self.function {
            Function::PercentRank => Type::Double,
            _ => Type::Int,
        }
    }

    pub(super) fn apply(
        &self,
        rows: &mut [&Row],
        output: &mut [Row],
        slot: usize,
        columns: &[super::Type],
        ranked: usize,
        emit_order: bool,
    ) -> Result<()> {
        if self.keys.is_empty() && !matches!(self.function, Function::PercentRank) {
            for (i, row) in output.iter_mut().enumerate() {
                let rank = if matches!(self.function, Function::RowNumber) {
                    ranked + i + 1
                } else {
                    1
                };
                row[slot] = Value::Int(rank.try_into().map_err(|_| "window rank overflow")?);
            }
            return Ok(());
        }
        // Evaluate keys once, after WHERE. Validate before infallible sorting.
        let mut keys = Vec::new();
        for key in &self.keys {
            let ty = key.column.ty(columns);
            let values = if let Expr::Slot(i) = &key.column {
                // The scan already owns these values for the lifetime of the window.
                WindowKey::Slot(*i)
            } else {
                let mut values = Vec::new();
                values
                    .try_reserve_exact(rows.len())
                    .map_err(|_| "not enough memory for window keys")?;
                for row in rows.iter() {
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
        if emit_order {
            // Follow each permutation cycle once without copying the ranked batch.
            for start in 0..indices.len() {
                let mut i = start;
                while indices[i] != start {
                    let next = indices[i];
                    rows.swap(i, next);
                    output.swap(i, next);
                    indices[i] = i;
                    i = next;
                }
                indices[i] = i;
            }
        }
        Ok(())
    }
}

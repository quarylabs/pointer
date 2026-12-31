mod autocomplete;
pub(crate) use autocomplete::execution_tokens;
mod compact;
mod constraint;
mod cte;
mod inspect;
pub(super) mod membership;
mod mutation;
mod reduction;
mod storage;
mod window;
use super::{Catalog, Expr, Output, Parser, Result, Token, Type, Value};
use mutation::Mutation;
pub(super) use mutation::{PendingAppend, StoredTable};
use reduction::Reduction;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, TryReserveError, hash_map::Entry};
use std::sync::Arc;
use window::Qualify;
pub(super) use window::Window;

pub(super) struct SelectAlias {
    pub(super) name: String,
    pub(super) slot: usize,
    pub(super) used: bool,
    pub(super) volatile: bool,
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum GroupKey {
    Null,
    Bool(bool),
    Text(Box<str>),
    TextList(Box<[Option<String>]>),
    Number(u64),
    Integer([u8; 16]),
}

impl GroupKey {
    fn new(value: &Value) -> Self {
        Self::typed(value, value.ty())
    }

    fn typed(value: &Value, ty: Type) -> Self {
        let n = match value {
            Value::Null => return Self::Null,
            Value::Bool(b) => return Self::Bool(*b),
            Value::Text(s) => return Self::Text(s.as_str().into()),
            Value::TextList(v) => return Self::TextList(v.as_slice().into()),
            Value::TinyInt(_)
            | Value::SmallInt(_)
            | Value::Int(_)
            | Value::BigInt(_)
            | Value::HugeInt(_) => {
                let n = value.integer().unwrap();
                if ty != Type::Double && !(-(1_i128 << 53)..=(1_i128 << 53)).contains(&n) {
                    return Self::Integer(n.to_ne_bytes());
                }
                n as f64
            }
            Value::Float(n) => f64::from(*n),
            Value::Real(n) => *n,
        };
        // Match numeric comparison across widths, signed zero and all NaNs.
        Self::Number(if n.is_nan() {
            f64::NAN.to_bits()
        } else if n == 0.0 {
            0
        } else {
            n.to_bits()
        })
    }
}

// Grouping only needs a total order compatible with equality. Compare string
// lengths first to avoid inspecting bytes for differently sized keys.
fn text_key(value: &Value) -> Option<(usize, &str)> {
    match value {
        Value::Text(s) => Some((s.len(), s)),
        _ => None,
    }
}

fn ordered_unique<'a, K: Ord>(
    rows: &'a [super::Row],
    slot: usize,
    key: impl Fn(&'a Value) -> Option<K>,
    mut emit: impl FnMut(usize),
) -> bool {
    let mut last = None;
    let mut seen_null = false;
    for (index, row) in rows.iter().enumerate() {
        if let Some(k) = key(&row[slot]) {
            if let Some(prev) = &last {
                match k.cmp(prev) {
                    std::cmp::Ordering::Less => return false,
                    std::cmp::Ordering::Equal => continue,
                    std::cmp::Ordering::Greater => {}
                }
            }
            last = Some(k);
        } else if std::mem::replace(&mut seen_null, true) {
            continue;
        }
        emit(index);
    }
    true
}

fn group_identity<'a>(
    rows: Cow<'a, [super::Row]>,
    slot: usize,
    ty: Type,
) -> Result<Vec<super::Row>> {
    let mut unique = Vec::with_capacity(rows.len());
    let mut emit = |row| unique.push(row);
    let ordered = match ty {
        Type::Text => ordered_unique(&rows, slot, text_key, &mut emit),
        ty if ty.integer() => ordered_unique(&rows, slot, Value::integer, &mut emit),
        _ => false,
    };
    if !ordered && ty == Type::Text {
        unique.clear();
        let mut seen = HashSet::new();
        for (index, row) in rows.iter().enumerate() {
            seen.try_reserve(1)
                .map_err(|_| "not enough memory for grouping")?;
            if seen.insert(text_key(&row[slot])) {
                unique.push(index);
            }
        }
    }
    if ordered || ty == Type::Text {
        return Ok(match rows {
            Cow::Borrowed(input) => {
                let mut output = Vec::with_capacity(unique.len());
                for index in unique {
                    output.push(match input[index].as_slice() {
                        [value] => vec![value.clone()],
                        _ => input[index].clone(),
                    });
                }
                output
            }
            Cow::Owned(input) if unique.len() == input.len() => input,
            Cow::Owned(mut input) => {
                let mut indices = unique.into_iter().peekable();
                let mut i = 0;
                input.retain(|_| {
                    let keep = indices.next_if_eq(&i).is_some();
                    i += 1;
                    keep
                });
                input
            }
        });
    }
    drop(unique);
    let mut rows = rows.into_owned();
    let mut seen = HashSet::new();
    seen.try_reserve(rows.len())
        .map_err(|_| "not enough memory for grouping")?;
    rows.retain(|row| seen.insert(GroupKey::new(&row[slot])));
    Ok(rows)
}

const MAX_PRODUCT_ROWS: usize = 1_000_000;
const MAX_QUERY_DEPTH: u8 = 24;

#[derive(Clone, Default)]
pub(super) struct Table {
    pub(super) types: Vec<Type>,
    pub(super) data: Output,
}

#[derive(PartialEq)]
pub(super) enum CreateMode {
    Error,
    Ignore,
    Replace,
}

pub(super) enum Statement {
    Sequence(super::sequence::Ddl),
    Threads(Option<Expr>),
    Create(
        String,
        CreateMode,
        Vec<String>,
        Vec<Type>,
        Vec<Option<Expr>>,
        Vec<constraint::Definition>,
    ),
    CreateAs(String, Query, CreateMode),
    Insert(
        String,
        Option<Vec<String>>,
        Query,
        Option<String>,
        Option<Box<mutation::ConflictClause>>,
        Vec<mutation::Returning>,
    ),
    Mutate(String, Mutation, Vec<membership::Input>),
    Read(Query),
}
#[derive(Clone)]
enum Destination<'a> {
    Read,
    Insert(&'a [&'a Expr]),
    Exists {
        keys: Vec<&'a SortKey>,
        needs_order: bool,
    },
}

impl Destination<'_> {
    fn exists() -> Self {
        Self::Exists {
            keys: vec![],
            needs_order: true,
        }
    }
}

struct SelectProjection<'a, 'b> {
    catalog: &'a Catalog,
    sequence_page: Option<(usize, usize)>,
    runtime_end: Option<&'b mut dyn FnMut() -> Result<usize>>,
    hidden_group: &'a mut Option<String>,
    sort_exprs: &'a mut Vec<Expr>,
    mode: Projection<'a>,
    order: &'a [SortKey],
    deferred: Vec<membership::Input>,
}

enum Projection<'a> {
    All {
        prior_rows: usize,
    },
    Exists {
        order: &'a [&'a SortKey],
        distinct: bool,
    },
}

#[derive(Clone, Default)]
pub(super) struct Query {
    settings: Option<super::Settings>,
    ctes: Box<[cte::Cte]>,
    inputs: Box<[membership::Input]>,
    anchor_inputs: usize,
    membership: bool,
    terms: Vec<Term>,
    order: Vec<SortKey>,
    sort_exprs: Vec<Expr>,
    limit: Option<RowCount>,
    offset: Option<RowCount>,
}

#[derive(Clone)]
enum RowCount {
    Literal(usize),
    Expression(Box<(Expr, Vec<membership::Input>)>),
}

impl RowCount {
    fn is_dynamic(&self) -> bool {
        matches!(self, Self::Expression(count) if count.0.has_sequence() || !count.1.is_empty())
    }

    fn fold(
        slot: &mut Option<Self>,
        null_value: usize,
        scope: &Catalog,
        catalog: &Catalog,
    ) -> Result<Option<usize>> {
        if !scope.schema_only && slot.as_ref().is_some_and(Self::is_dynamic) {
            return Ok(None);
        }
        if let Some(count) = slot {
            count.materialize_inputs(scope, catalog)?;
        }
        slot.take().map(|n| n.count(null_value, scope)).transpose()
    }

    fn materialize_inputs(&mut self, scope: &Catalog, catalog: &Catalog) -> Result<()> {
        if let Self::Expression(count) = self {
            for input in count.1.drain(..) {
                input.materialize(scope, catalog)?;
            }
        }
        Ok(())
    }

    fn count(self, null_value: usize, catalog: &Catalog) -> Result<usize> {
        let expression = match self {
            Self::Literal(n) => return Ok(n),
            Self::Expression(expression) => expression,
        };
        let (mut expr, _) = *expression;
        if catalog.schema_only {
            expr.bind_scope(&[], &mut [], 0, 0, &[])?;
            if expr.literal_expression()
                && let Ok(value) = expr.eval(&[])
                && let Ok(Value::BigInt(n)) = value.cast(Type::BigInt)
                && n < 0
            {
                return Err("expected nonnegative row count".into());
            }
            return Ok(null_value);
        }
        match expr.eval_constant()?.cast(Type::Int)? {
            Value::Int(n) if n >= 0 => Ok(n as usize),
            Value::Null => Ok(null_value),
            _ => Err("expected nonnegative row count".into()),
        }
    }
}

#[derive(Clone)]
struct SortKey<C = SortColumn> {
    column: C,
    descending: bool,
    null_order: NullPlacement,
}

#[derive(Clone)]
enum NullPlacement {
    Explicit(bool),
    Session(Arc<std::sync::OnceLock<NullOrder>>),
}

#[derive(Clone, Copy, Default)]
pub(super) enum NullOrder {
    First,
    #[default]
    Last,
    FirstOnAsc,
    FirstOnDesc,
}

impl NullOrder {
    pub(super) fn parse(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "nulls_first" | "nulls first" | "null first" | "first" => Ok(Self::First),
            "nulls_last" | "nulls last" | "null last" | "last" => Ok(Self::Last),
            "nulls_first_on_asc_last_on_desc" | "sqlite" | "mysql" => Ok(Self::FirstOnAsc),
            "nulls_last_on_asc_first_on_desc" | "postgres" => Ok(Self::FirstOnDesc),
            _ => Err(format!(
                "Unrecognized parameter for option NULL_ORDER \"{value}\""
            )),
        }
    }

    fn first(self, descending: bool) -> bool {
        match self {
            Self::First => true,
            Self::Last => false,
            Self::FirstOnAsc => !descending,
            Self::FirstOnDesc => descending,
        }
    }
}

#[derive(Clone)]
enum SortColumn {
    All,
    Expression(usize),
    Name(String),
    Position(usize),
}

impl SortKey {
    fn resolve(
        &self,
        branches: &[Vec<String>],
        hidden_group: Option<&str>,
    ) -> Result<std::ops::Range<usize>> {
        let index = match &self.column {
            SortColumn::All => return Ok(0..branches[0].len()),
            SortColumn::Expression(i) => branches[0].len() + i,
            SortColumn::Position(n) if (1..=branches[0].len()).contains(n) => n - 1,
            SortColumn::Position(_) => return Err("ORDER BY position out of range".into()),
            SortColumn::Name(name) => {
                let mut slot = None;
                for names in branches {
                    for (i, n) in names.iter().enumerate() {
                        if n.eq_ignore_ascii_case(name)
                            && slot.replace(i).is_some_and(|old| old != i)
                        {
                            return Err(format!("ambiguous ORDER BY column {name}"));
                        }
                    }
                }
                slot.or_else(|| (hidden_group == Some(name)).then_some(branches[0].len()))
                    .ok_or_else(|| format!("unknown ORDER BY column {name}"))?
            }
        };
        Ok(index..index + 1)
    }
}
impl<C> SortKey<C> {
    fn compare_as(&self, a: &Value, b: &Value, ty: Type) -> std::cmp::Ordering {
        let (a_null, b_null) = (a == &Value::Null, b == &Value::Null);
        if a_null || b_null {
            let first = match &self.null_order {
                NullPlacement::Explicit(first) => *first,
                NullPlacement::Session(order) => order
                    .get()
                    .expect("statement settings")
                    .first(self.descending),
            };
            return if first {
                b_null.cmp(&a_null)
            } else {
                a_null.cmp(&b_null)
            };
        }
        // Compare mixed numeric keys at a single width without rounding stored values.
        let order = if ty == Type::Double
            && let (Some(a), Some(b)) = (a.integer(), b.integer())
        {
            (a as f64).partial_cmp(&(b as f64)).unwrap()
        } else {
            a.compare(b).expect("validated sort column")
        };
        if self.descending {
            order.reverse()
        } else {
            order
        }
    }
}
#[derive(Clone)]
pub(super) enum Term {
    Grouped(Box<Query>),
    ShowTables,
    Describe(String),
    Values(Vec<Vec<Option<Expr>>>),
    Select {
        distinct: bool,
        items: Vec<Item>,
        sources: Vec<FromItem>,
        filter: Option<Expr>,
        group: Option<Expr>,
        qualify: Option<Box<Qualify>>,
    },
}
#[derive(Clone)]
pub(super) enum Item {
    Window(Window, Option<String>),
    Star,
    Expression(Expr, Option<String>),
    Aggregate(Aggregate, Option<String>),
    QualifiedStar(String),
}
impl Item {
    fn alias(&self) -> Option<&str> {
        match self {
            Self::Expression(_, alias) | Self::Window(_, alias) | Self::Aggregate(_, alias) => {
                alias.as_deref()
            }
            Self::Star | Self::QualifiedStar(_) => None,
        }
    }
}

#[derive(Clone)]
enum AggregateKind {
    Reduce(Reduction),
    Count,
    Min,
    Max,
    Sum,
    Product,
}

#[derive(Clone)]
pub(super) struct Aggregate {
    kind: AggregateKind,
    arg: Expr,
    distinct: bool,
    filter: Option<Box<Expr>>,
}

#[derive(Default)]
struct Distinct {
    small: Vec<u64>,
    seen: HashSet<(usize, GroupKey)>,
}

impl Distinct {
    fn insert(&mut self, group: usize, value: &Value) -> Result<bool> {
        let key = GroupKey::new(value);
        // A single word per group avoids hashing small integral keys. Use
        // the normalized key so 1 and 1.0 always take the same path.
        if let GroupKey::Number(bits) = key {
            let n = f64::from_bits(bits);
            let index = n as u32;
            if n == f64::from(index) && index < u64::BITS {
                if self.small.len() <= group {
                    self.small
                        .try_reserve(group + 1 - self.small.len())
                        .map_err(|_| "not enough memory for DISTINCT")?;
                    self.small.resize(group + 1, 0);
                }
                let word = &mut self.small[group];
                let bit = 1u64 << index;
                let fresh = *word & bit == 0;
                *word |= bit;
                return Ok(fresh);
            }
        }
        self.seen
            .try_reserve(1)
            .map_err(|_| "not enough memory for DISTINCT")?;
        Ok(self.seen.insert((group, key)))
    }
}

impl Aggregate {
    // Direct column reductions can borrow values instead of evaluating and
    // cloning a scalar for each input row.
    fn reduce(&self, rows: &[super::Row], columns: &[Type]) -> Option<Value> {
        if self.filter.is_some() {
            return None;
        }
        let result = match (&self.kind, &self.arg, self.distinct) {
            (AggregateKind::Count, Expr::Literal(Value::Int(1)), false) => {
                Value::BigInt(rows.len() as i64)
            }
            (AggregateKind::Count, Expr::Slot(i), false) => {
                let mut n = 0;
                for row in rows {
                    n += i64::from(!matches!(row[*i], Value::Null));
                }
                Value::BigInt(n)
            }
            (
                AggregateKind::Sum | AggregateKind::Reduce(Reduction::Avg { .. }),
                Expr::Slot(i),
                false,
            ) if columns[*i].integer() || columns[*i] == Type::Null => {
                let mut sum = 0i128;
                let mut count = 0;
                for row in rows {
                    match row[*i] {
                        Value::Null => continue,
                        Value::TinyInt(n) => sum += i128::from(n),
                        Value::SmallInt(n) => sum += i128::from(n),
                        Value::Int(n) => sum += i128::from(n),
                        Value::BigInt(n) => sum += i128::from(n),
                        Value::HugeInt(n) => sum = sum.checked_add(n)?,
                        _ => return None,
                    }
                    count += 1;
                }
                if count == 0 {
                    Value::Null
                } else if matches!(self.kind, AggregateKind::Sum) {
                    Value::HugeInt(sum)
                } else {
                    Value::Real(reduction::integer_average(sum, count))
                }
            }
            (AggregateKind::Min | AggregateKind::Max, Expr::Slot(i), _)
                if columns[*i].integer() || columns[*i] == Type::Null =>
            {
                let mut best = None;
                let less = matches!(self.kind, AggregateKind::Min);
                for row in rows {
                    if matches!(row[*i], Value::Null) {
                        continue;
                    }
                    let n = row[*i].integer()?;
                    if best.is_none_or(|(b, _)| if less { n < b } else { n > b }) {
                        best = Some((n, &row[*i]));
                    }
                }
                best.map_or(Value::Null, |(_, value)| value.clone())
            }
            (AggregateKind::Min | AggregateKind::Max, Expr::Slot(i), _)
                if columns[*i] == Type::Text =>
            {
                let mut best: Option<&str> = None;
                let less = matches!(self.kind, AggregateKind::Min);
                for row in rows {
                    if let Value::Text(text) = &row[*i] {
                        let s = text.as_str();
                        if best.is_none_or(|b| if less { s < b } else { s > b }) {
                            best = Some(s);
                        }
                    }
                }
                best.map_or(Value::Null, |s| Value::Text(s.to_owned()))
            }
            (AggregateKind::Count, Expr::Slot(i), true) if columns[*i] == Type::Text => {
                let mut n = 0;
                if !ordered_unique(rows, *i, text_key, |index| {
                    n += i64::from(!matches!(rows[index][*i], Value::Null))
                }) {
                    return None;
                }
                Value::BigInt(n)
            }
            _ => return None,
        };
        Some(result)
    }

    fn bind_type(&mut self, input: Type) -> Result<Type> {
        use AggregateKind::*;
        if self.distinct && input == Type::Mixed {
            return Err("unsupported mixed DISTINCT types".into());
        }
        match &mut self.kind {
            Reduce(kind) => kind.bind_type(input),
            Count => Ok(Type::BigInt),
            Min | Max => Ok(input),
            Sum if input.integer() || matches!(input, Type::Bool | Type::Null) => Ok(Type::HugeInt),
            Sum | Product
                if input.integer() || matches!(input, Type::Null | Type::Float | Type::Double) =>
            {
                Ok(Type::Double)
            }
            _ => Err("expected number in SUM or PRODUCT".into()),
        }
    }

    fn update(
        &mut self,
        state: &mut Value,
        value: Value,
        result_type: Type,
        row: &[Value],
        group: usize,
    ) -> Result<()> {
        use AggregateKind::*;
        match &mut self.kind {
            Reduce(kind) => kind.update(state, value, row, group)?,
            Count => {
                let Value::BigInt(n) = state else {
                    unreachable!()
                };
                *n = n.checked_add(1).ok_or("integer overflow")?;
            }
            Sum if result_type == Type::HugeInt => {
                let n = match value {
                    Value::Bool(b) => i128::from(b),
                    _ => value.integer().ok_or("expected integer in SUM")?,
                };
                let total = match state {
                    Value::Null => n,
                    Value::HugeInt(total) => total.checked_add(n).ok_or("integer overflow")?,
                    _ => unreachable!(),
                };
                *state = Value::HugeInt(total);
            }
            Sum | Product => {
                let value = value.cast(result_type)?;
                *state = if *state == Value::Null {
                    value
                } else {
                    let op = if matches!(self.kind, Sum) {
                        Token::Plus
                    } else {
                        Token::Mul
                    };
                    state.binary(&op, &value)?
                };
            }
            Min | Max => {
                let better = if matches!(self.kind, Min) {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
                if *state == Value::Null || value.compare(state)? == better {
                    *state = value;
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct FromItem {
    first: Source,
    joins: Vec<(Join, Source, Condition)>,
}

#[derive(Clone)]
enum Condition {
    Cross,
    Natural,
    On(Expr),
    Using(Vec<String>),
}

#[derive(Clone, Copy, PartialEq)]
enum Join {
    Cross,
    Inner,
    Left,
    Right,
    Full,
    Semi,
    Anti,
}

fn copy_scan(rows: &[super::Row]) -> std::result::Result<Vec<super::Row>, TryReserveError> {
    fn copy_text(text: &str) -> std::result::Result<String, TryReserveError> {
        let mut copy = String::new();
        copy.try_reserve_exact(text.len())?;
        copy.push_str(text);
        Ok(copy)
    }

    let mut output = Vec::new();
    output.try_reserve_exact(rows.len())?;
    for row in rows {
        let mut copy = Vec::new();
        copy.try_reserve_exact(row.len())?;
        for value in row {
            copy.push(match value {
                Value::Text(text) => Value::Text(copy_text(text)?),
                Value::TextList(items) => {
                    let mut list = Vec::new();
                    list.try_reserve_exact(items.len())?;
                    for item in items {
                        list.push(item.as_deref().map(copy_text).transpose()?);
                    }
                    Value::TextList(list)
                }
                scalar => scalar.clone(),
            });
        }
        output.push(copy);
    }
    Ok(output)
}

struct Input<'a> {
    branch_ends: Vec<usize>,
    names: Vec<super::Binding>,
    columns: Vec<Type>,
    rows: Cow<'a, [super::Row]>,
}

impl Input<'_> {
    fn into_owned(self) -> Input<'static> {
        Input {
            branch_ends: self.branch_ends,
            names: self.names,
            columns: self.columns,
            rows: Cow::Owned(self.rows.into_owned()),
        }
    }

    fn join(&mut self, kind: Join, mut right: Input<'_>, condition: Condition) -> Result<()> {
        self.branch_ends.clear();
        let left_width = self.columns.len();
        let right_width = right.columns.len();
        let left_names = self.names.len();
        let existence = matches!(kind, Join::Semi | Join::Anti);
        let mut predicates = vec![];
        let mut coalesce = vec![];
        self.columns.extend_from_slice(&right.columns);
        let keys = match condition {
            Condition::Cross => vec![],
            Condition::On(expr) => {
                predicates.push(expr);
                vec![]
            }
            Condition::Using(keys) => keys,
            Condition::Natural => {
                let candidates: HashSet<_> = right
                    .names
                    .iter()
                    .filter(|b| b.visible.is_some())
                    .map(|b| b.name.to_ascii_lowercase())
                    .collect();
                let keys: Vec<_> = self
                    .names
                    .iter()
                    .filter(|b| b.visible.is_some())
                    .map(|b| b.name.to_ascii_lowercase())
                    .filter(|name| candidates.contains(name))
                    .collect();
                if keys.is_empty() {
                    return Err("No columns found to join on in NATURAL JOIN".into());
                }
                keys
            }
        };
        for key in keys {
            let (li, l) = super::Binding::using_key(&self.names, &key)?;
            let (ri, r) = super::Binding::using_key(&right.names, &key)?;
            let r = left_width + r;
            predicates.push(Expr::Binary(
                Box::new(Expr::Slot(l)),
                Token::Eq,
                Box::new(Expr::Slot(r)),
            ));
            right.names[ri].visible = None;
            if kind == Join::Right {
                self.names[li].visible = Some(r);
            } else if kind == Join::Full {
                let ty = self.columns[l].common(self.columns[r]);
                if ty == Type::Mixed {
                    return Err(format!("incompatible USING types for {key}"));
                }
                self.names[li].visible = Some(self.columns.len());
                coalesce.push((l, r));
                self.columns.push(ty);
            }
        }
        self.names
            .extend(right.names.into_iter().map(|b| b.offset(left_width)));
        for expr in &mut predicates {
            expr.bind(&self.names, &self.columns)?;
        }
        if existence {
            self.names.truncate(left_names);
            self.columns.truncate(left_width);
        }
        if self.rows.len().saturating_mul(right.rows.len()) > MAX_PRODUCT_ROWS {
            return Err("cross product limit".into());
        }
        let mut rows = vec![];
        let mut matched_right = vec![false; right.rows.len()];
        for mut left in std::mem::take(&mut self.rows).into_owned() {
            let mut matched = false;
            for (i, r) in right.rows.iter().enumerate() {
                left.extend_from_slice(r);
                let mut hit = true;
                for expr in &predicates {
                    if !expr.matches_filter(&left, false)? {
                        hit = false;
                        break;
                    }
                }
                if hit && !existence {
                    rows.push(left.clone());
                }
                left.truncate(left_width);
                if hit {
                    matched = true;
                    if existence {
                        break;
                    }
                    matched_right[i] = true;
                }
            }
            if existence && matched == (kind == Join::Semi) {
                rows.push(left);
            } else if !matched && matches!(kind, Join::Left | Join::Full) {
                left.resize(left_width + right_width, Value::Null);
                rows.push(left);
            }
        }
        if matches!(kind, Join::Right | Join::Full) {
            for (matched, r) in matched_right.into_iter().zip(right.rows.iter()) {
                if !matched {
                    let mut row = vec![Value::Null; left_width];
                    row.extend_from_slice(r);
                    rows.push(row);
                }
            }
        }
        if rows.len() > MAX_PRODUCT_ROWS {
            return Err("join result limit".into());
        }
        if !coalesce.is_empty() {
            for row in &mut rows {
                for &(l, r) in &coalesce {
                    let value = if row[l] == Value::Null {
                        &row[r]
                    } else {
                        &row[l]
                    };
                    row.push(value.clone().cast(self.columns[row.len()])?);
                }
            }
        }
        self.rows = Cow::Owned(rows);
        Ok(())
    }
}

mod csv;

#[derive(Clone)]
struct Source {
    relation: Relation,
    alias: Option<String>,
    columns: Vec<String>,
}
impl Source {
    // Only plain projections have a one-to-one mapping from items to
    // bindings, with no internal consumers such as DISTINCT or ORDER BY.
    fn sequence_projection(&mut self) -> Option<&mut [Item]> {
        let Relation::Derived(query) = &mut self.relation else {
            return None;
        };
        let [
            Term::Select {
                distinct: false,
                items,
                group: None,
                qualify: None,
                ..
            },
        ] = query.terms.as_mut_slice()
        else {
            return None;
        };
        if query.order.is_empty()
            && items
                .iter()
                .all(|item| matches!(item, Item::Expression(..)))
            && items
                .iter()
                .any(|item| matches!(item, Item::Expression(expr, _) if expr.has_sequence()))
        {
            Some(items)
        } else {
            None
        }
    }

    fn rejects_all(&self, filter: Option<&Expr>) -> bool {
        let Relation::Derived(query) = &self.relation else {
            return false;
        };
        query.guaranteed_empty()
            || filter.is_some_and(|expr| self.constant_filter(expr) == Some(false))
    }

    fn constant_value(&self, expr: &Expr) -> Option<Value> {
        let Expr::Column(table, name) = expr else {
            return expr.literal_value();
        };
        if table
            .as_deref()
            .is_some_and(|t| Some(t) != self.qualifier())
        {
            return None;
        }
        let Relation::Derived(query) = &self.relation else {
            return None;
        };
        let value = match query.terms.as_slice() {
            [Term::Select { items, .. }] => {
                let mut found = None;
                for (i, item) in items.iter().enumerate() {
                    let Item::Expression(x, _) = item else {
                        return None;
                    };
                    let column = self
                        .columns
                        .get(i)
                        .map(String::as_str)
                        .or_else(|| item.alias())
                        .or(match x {
                            Expr::Column(_, n) => Some(n.as_str()),
                            _ => None,
                        })?;
                    if column.eq_ignore_ascii_case(name) && found.replace(x).is_some() {
                        return None;
                    }
                }
                found?
            }
            [Term::Values(rows)] if rows.len() == 1 => {
                let slot = self
                    .columns
                    .iter()
                    .position(|n| n.eq_ignore_ascii_case(name))?;
                rows[0].get(slot)?.as_ref()?
            }
            _ => return None,
        };
        value.literal_value()
    }

    // Only fold a predicate when its inputs are fixed by the derived projection.
    // Binding still runs on the original expressions, including discarded outputs.
    fn constant_filter(&self, filter: &Expr) -> Option<bool> {
        match filter {
            Expr::Binary(
                l,
                op @ (Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq),
                r,
            ) => {
                let (l, r) = (self.constant_value(l)?, self.constant_value(r)?);
                if l != Value::Null
                    && r != Value::Null
                    && (l.integer().is_none() || r.integer().is_none())
                {
                    return None;
                }
                Some(l.binary(op, &r).ok()? == Value::Bool(true))
            }
            Expr::IsNull(x, negated) => Some((self.constant_value(x)? == Value::Null) != *negated),
            _ => None,
        }
    }

    fn qualifier(&self) -> Option<&str> {
        self.alias.as_deref().or(match &self.relation {
            Relation::Table(name) => Some(name),
            Relation::Range(kind, ..) => Some(kind.name()),
            Relation::Tokenize(_) => Some("sql_tokenize"),
            Relation::Autocomplete(_) => Some("sql_auto_complete"),
            Relation::DatabaseSize => Some("pragma_database_size"),
            Relation::Derived(_) | Relation::Csv(_) => None,
        })
    }
}
#[derive(Clone)]
enum Relation {
    Table(String),
    Derived(Query),
    DatabaseSize,
    Tokenize(Box<Expr>),
    Autocomplete(Box<autocomplete::Arguments>),
    Range(RangeKind, Vec<Expr>, Option<usize>),
    Csv(Box<csv::Scan>),
}

#[derive(Clone, Copy)]
enum RangeKind {
    Range,
    GenerateSeries,
}

impl RangeKind {
    fn name(self) -> &'static str {
        match self {
            Self::Range => "range",
            Self::GenerateSeries => "generate_series",
        }
    }
}

fn range(
    kind: RangeKind,
    args: Vec<Expr>,
    threads: &super::threads::Threads,
    append_spare: Option<usize>,
) -> Result<Table> {
    let mut bounds = vec![];
    let mut empty = false;
    for mut arg in args {
        arg.bind(&[], &[])?;
        match arg.eval(&[])? {
            Value::TinyInt(n) => bounds.push(i128::from(n)),
            Value::SmallInt(n) => bounds.push(i128::from(n)),
            Value::Int(n) => bounds.push(i128::from(n)),
            Value::BigInt(n) => bounds.push(i128::from(n)),
            Value::Null => empty = true,
            _ => return Err("expected integer range bound".into()),
        }
    }
    if empty {
        return Ok(Table::range(kind, vec![]));
    }
    let (start, end, step) = match *bounds.as_slice() {
        [end] => (0, end, 1),
        [start, end] => (start, end, 1),
        [start, end, step] => (start, end, step),
        _ => return Err("expected one to three range arguments".into()),
    };
    if step == 0 {
        return Err("zero range step".into());
    }
    // Compute in the widened bound type so even the full signed span fits.
    let distance = (end - start) * step.signum();
    let len = match kind {
        RangeKind::Range => (distance.max(0) + step.abs() - 1) / step.abs(),
        RangeKind::GenerateSeries if distance < 0 => 0,
        RangeKind::GenerateSeries => distance / step.abs() + 1,
    };
    if len > MAX_PRODUCT_ROWS as i128 {
        return Err("range limit".into());
    }
    let mut rows = Vec::new();
    rows.try_reserve_exact(len as usize)
        .map_err(|_| "not enough memory for range")?;
    // Only a direct append must fit both the value allocations and the
    // destination growth. Reads and empty tables reuse the range buffer.
    if let Some(spare) = append_spare
        && len as usize * size_of::<crate::Row>() > crate::threads::PARALLEL_ROW_BYTES
    {
        let payload = len as usize * (size_of::<Value>() + align_of::<Value>());
        let growth = (len as usize).saturating_sub(spare) * size_of::<crate::Row>();
        Vec::<u8>::new()
            .try_reserve_exact(payload + growth)
            .map_err(|_| "not enough memory for range")?;
    }
    rows.resize_with(len as usize, Vec::new);
    threads.for_rows(&mut rows, |offset, chunk| {
        // Construct the diagnostic while memory is still available.
        let error = "not enough memory for range".into();
        for (i, row) in chunk.iter_mut().enumerate() {
            if row.try_reserve_exact(1).is_err() {
                return Err(error);
            }
            row.push(Value::BigInt((start + (offset + i) as i128 * step) as i64));
        }
        Ok(())
    })?;
    Ok(Table::range(kind, rows))
}

impl Table {
    fn promote_wide_doubles(&mut self) -> Result<()> {
        for (i, &ty) in self.types.iter().enumerate() {
            if ty == Type::Double {
                for row in &mut self.data.rows {
                    if matches!(row[i], Value::BigInt(_) | Value::HugeInt(_)) {
                        row[i] = row[i].clone().cast(ty)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn range(kind: RangeKind, rows: Vec<super::Row>) -> Self {
        Self {
            types: vec![Type::BigInt],
            data: Output {
                names: vec![kind.name().into()],
                rows,
            },
        }
    }

    fn cast_rows(types: &[Type], rows: &mut [super::Row]) -> Result<()> {
        if let [ty] = types
            && rows.iter().all(|row| row[0].ty() == *ty)
        {
            return Ok(());
        }
        for row in rows {
            for (v, t) in row.iter_mut().zip(types) {
                if v.ty() != *t {
                    *v = v.clone().cast(*t)?;
                }
            }
        }
        Ok(())
    }
}

impl Parser {
    fn aggregate(&mut self) -> Result<Option<Aggregate>> {
        use AggregateKind::*;
        let kind = if self.function("count") {
            Count
        } else if self.function("min") {
            Min
        } else if self.function("max") {
            Max
        } else if self.function("sum") {
            Sum
        } else if self.function("product") {
            Product
        } else {
            return self.reduction();
        };
        let distinct = self.keyword("distinct");
        let arg = if matches!(kind, Count)
            && !distinct
            && (self.eat(Token::Mul) || self.peek() == &Token::RParen)
        {
            Expr::Literal(Value::Int(1))
        } else {
            self.expr(0, 0)?
        };
        self.expect(Token::RParen)?;
        Ok(Some(Aggregate {
            kind,
            arg,
            distinct,
            filter: None,
        }))
    }

    pub(super) fn function(&mut self, name: &str) -> bool {
        matches!(self.tokens.as_slice().get(1), Some(Token::LParen))
            && self.keyword(name)
            && self.eat(Token::LParen)
    }
    pub(super) fn require(&mut self, k: &str) -> Result<()> {
        if self.keyword(k) {
            Ok(())
        } else {
            Err(format!("expected {k}"))
        }
    }
    pub(super) fn ident(&mut self) -> Result<String> {
        Ok(self.declared_name()?.to_ascii_lowercase())
    }
    fn declared_name(&mut self) -> Result<String> {
        match self.tokens.next() {
            Some(Token::Word(w)) => Ok(w.value),
            _ => Err("expected identifier".into()),
        }
    }
    fn table_alias(&mut self) -> Result<Option<String>> {
        // DuckDB TableAliasWithoutAs takes Identifier, not the narrower BareColLabel.
        // Pinned PEG keywords outside the unreserved and column-name categories.
        #[rustfmt::skip]
        const RESERVED: &[&str] = &[
            "all", "analyse", "analyze", "and", "anti", "any", "array", "as", "asc", "asof",
            "asymmetric", "at", "authorization", "binary", "both", "by", "case", "cast", "check",
            "collate", "collation", "column", "concurrently", "constraint", "create", "cross",
            "default", "deferrable", "desc", "describe", "distinct", "do", "else", "end",
            "except", "false", "fetch", "for", "foreign", "freeze", "from", "full", "glob",
            "group", "having", "ilike", "in", "initially", "inner", "intersect", "into", "is",
            "isnull", "join", "lambda", "lateral", "leading", "left", "like", "limit",
            "match_recognize", "natural", "not", "notnull", "null", "offset", "on", "only", "or",
            "order", "outer", "overlaps", "pivot", "pivot_longer", "pivot_wider", "placing",
            "positional", "primary", "qualify", "references", "returning", "right", "select",
            "semi", "show", "similar", "some", "summarize", "symmetric", "table", "tablesample",
            "then", "to", "trailing", "true", "union", "unique", "unpack", "unpivot", "using",
            "variadic", "verbose", "when", "where", "window", "with",
        ];
        if self.keyword("as") {
            return self.ident().map(Some);
        }
        let Token::Word(word) = self.peek() else {
            return Ok(None);
        };
        let name = word.value.to_ascii_lowercase();
        if word.quote_style.is_none() && RESERVED.binary_search(&name.as_str()).is_ok() {
            return Ok(None);
        }
        self.tokens.next();
        Ok(Some(name))
    }

    fn alias(&mut self) -> Result<Option<String>> {
        if self.keyword("as")
            || matches!(self.peek(),Token::Word(w) if w.quote_style.is_some() || w.keyword==sqlparser::keywords::Keyword::NoKeyword)
        {
            Ok(Some(self.declared_name()?))
        } else {
            Ok(None)
        }
    }
    pub(super) fn statement(&mut self) -> Result<Statement> {
        if self.keyword("create") {
            let replace = self.keyword("or");
            if replace {
                self.require("replace")?;
            }
            let local = usize::from(self.at_keyword(0, "local"));
            if (self.at_keyword(local, "temporary") || self.at_keyword(local, "temp"))
                && self.at_keyword(local + 1, "sequence")
            {
                self.keyword("local");
                self.tokens.next();
                self.require("sequence")?;
                return self.create_sequence(replace, true);
            }
            if self.keyword("sequence") {
                return self.create_sequence(replace, false);
            }
            self.require("table")?;
            let if_missing = matches!(self.tokens.as_slice().get(1), Some(Token::Word(w)) if w.value.eq_ignore_ascii_case("not"))
                && self.keyword("if");
            let mode = if if_missing {
                if replace {
                    return Err("OR REPLACE cannot be combined with IF NOT EXISTS".into());
                }
                self.require("not")?;
                self.require("exists")?;
                CreateMode::Ignore
            } else if replace {
                CreateMode::Replace
            } else {
                CreateMode::Error
            };
            let name = self.declared_name()?;
            if self.keyword("as") {
                return Ok(Statement::CreateAs(name, self.top_level_query(0)?, mode));
            }
            if if_missing {
                return Err("IF NOT EXISTS requires CREATE TABLE AS".into());
            }
            self.expect(Token::LParen)?;
            let mut names = vec![];
            let mut types = vec![];
            let mut defaults = vec![];
            let mut constraints = vec![];
            loop {
                if let Some(key) = self.table_key()? {
                    constraints.push(key);
                } else {
                    let col = self.declared_name()?;
                    if names.iter().any(|n: &String| n.eq_ignore_ascii_case(&col)) {
                        return Err(format!("duplicate column {col}"));
                    }
                    types.push(self.ty()?);
                    defaults.push(
                        self.column_constraints(&col.to_ascii_lowercase(), &mut constraints)?,
                    );
                    names.push(col);
                }
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
            Ok(Statement::Create(
                name,
                mode,
                names,
                types,
                defaults,
                constraints,
            ))
        } else if self.keyword("insert") {
            self.require("into")?;
            let name = self.ident()?;
            let alias = self.keyword("as").then(|| self.ident()).transpose()?;
            // (values) and (values, b) are target lists, unlike (VALUES (...)).
            let columns = if matches!(
                self.tokens.as_slice(),
                [
                    Token::LParen,
                    Token::Word(_),
                    Token::Comma | Token::RParen,
                    ..
                ]
            ) {
                self.tokens.next();
                let mut list = vec![self.ident()?];
                while self.eat(Token::Comma) {
                    list.push(self.ident()?);
                }
                self.expect(Token::RParen)?;
                Some(list)
            } else {
                None
            };
            let query = self.insert_source()?;
            let conflict = self.conflict_clause()?;
            Ok(Statement::Insert(
                name,
                columns,
                query,
                alias,
                conflict,
                self.returning()?,
            ))
        } else if self.keyword("update") {
            let name = self.ident()?;
            let alias = if self.at_keyword(0, "set") {
                None
            } else {
                self.table_alias()?
            };
            self.require("set")?;
            let mut assignments = vec![];
            loop {
                let column = self.ident()?;
                self.expect(Token::Eq)?;
                assignments.push((column, self.expr(0, 0)?));
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            let sources = self.parse_from_clause(0)?;
            if !sources.is_empty() {
                let mut names = HashSet::from([alias.as_deref().unwrap_or(&name)]);
                for item in &sources {
                    for source in
                        std::iter::once(&item.first).chain(item.joins.iter().map(|(_, s, _)| s))
                    {
                        if let Some(q) = source.qualifier()
                            && !names.insert(q)
                        {
                            return Err(format!("duplicate table alias {q}"));
                        }
                    }
                }
            }
            Ok(Statement::Mutate(
                name,
                Mutation::Update {
                    assignments,
                    alias,
                    sources,
                    filter: self.filter()?,
                    returning: self.returning()?,
                },
                std::mem::take(&mut self.inputs),
            ))
        } else if self.keyword("delete") {
            self.require("from")?;
            let name = self.ident()?;
            let alias = self.table_alias()?;
            let sources = self.parse_sources("using", 0)?;
            Ok(Statement::Mutate(
                name,
                Mutation::Delete {
                    alias,
                    sources,
                    filter: self.filter()?,
                    returning: self.returning()?,
                },
                std::mem::take(&mut self.inputs),
            ))
        } else if self.keyword("alter") {
            self.require("table")?;
            Ok(Statement::Mutate(self.ident()?, self.alter()?, vec![]))
        } else if self.keyword("drop") {
            if self.keyword("sequence") {
                return self.drop_sequence();
            }
            self.require("table")?;
            let if_exists = self.keyword("if");
            if if_exists {
                self.require("exists")?;
            }
            let name = self.ident()?;
            // All supported constraints belong to the table; there are no external dependents.
            self.keyword("cascade");
            Ok(Statement::Mutate(
                name,
                Mutation::DropTable { if_exists },
                vec![],
            ))
        } else {
            Ok(Statement::Read(self.top_level_query(0)?))
        }
    }
    fn filter(&mut self) -> Result<Option<Expr>> {
        self.keyword("where").then(|| self.expr(0, 0)).transpose()
    }
    fn top_level_query(&mut self, depth: u8) -> Result<Query> {
        let mut query = self.query(depth)?;
        // Nested results can feed scalar assignments and order-sensitive aggregates.
        if query.terms.len() > 1 && query.order.is_empty() {
            query.settings = Some(self.settings.get_or_insert_default().clone());
        }
        Ok(query)
    }

    fn insert_source(&mut self) -> Result<Query> {
        let mut depth = 0;
        while self.eat(Token::LParen) {
            depth += 1;
            if depth > MAX_QUERY_DEPTH {
                return Err("query depth limit".into());
            }
        }
        // Keep direct VALUES destination casts and prepared parameter inference.
        if depth > 0 && !self.at_keyword(0, "values") {
            return Err("expected VALUES".into());
        }
        let query = self.top_level_query(depth)?;
        for _ in 0..depth {
            self.expect(Token::RParen)?;
        }
        Ok(query)
    }
    pub(super) fn query(&mut self, depth: u8) -> Result<Query> {
        if depth > MAX_QUERY_DEPTH {
            return Err("query depth limit".into());
        }
        if self.keyword("show") || self.keyword("describe") || self.keyword("desc") {
            return Ok(Query {
                terms: vec![self.inspection()?],
                ..Query::default()
            });
        }
        let ctes = self.with_clause(depth)?;
        let previous_depth = std::mem::replace(&mut self.query_depth, depth);
        let start = self.inputs.len();
        let mut anchor_inputs = 0;
        let mut terms = vec![];
        loop {
            if self.outer_depth > 0 && self.eat(Token::LParen) {
                terms.push(Term::Grouped(Box::new(self.query(depth + 1)?)));
                self.expect(Token::RParen)?;
            } else if self.keyword("values") {
                terms.push(self.values()?)
            } else {
                let leading = self.parse_from_clause(depth)?;
                let implicit_star = if leading.is_empty() {
                    self.require("select")?;
                    false
                } else {
                    !self.keyword("select")
                };
                let distinct = !implicit_star && self.keyword("distinct");
                if distinct && self.keyword("on") {
                    return Err("DISTINCT ON is not supported".into());
                }
                let projection_start = self.inputs.len();
                let mut items = vec![];
                loop {
                    let start = self.inputs.len();
                    if implicit_star {
                        items.push(Item::Star);
                        break;
                    }
                    if self.eat(Token::Mul) {
                        items.push(Item::Star)
                    } else if matches!(
                        self.tokens.as_slice(),
                        [Token::Word(_), Token::Period, Token::Mul, ..]
                    ) {
                        let table = self.ident()?;
                        self.expect(Token::Period)?;
                        self.expect(Token::Mul)?;
                        items.push(Item::QualifiedStar(table))
                    } else if let Some(mut agg) = self.aggregate()? {
                        if self.function("filter") {
                            self.keyword("where");
                            let predicate = self.expr(0, 0)?;
                            if let AggregateKind::Reduce(Reduction::Positional(position)) =
                                &mut agg.kind
                            {
                                position.filter = Some(predicate);
                            } else {
                                agg.filter = Some(Box::new(predicate));
                            }
                            self.expect(Token::RParen)?;
                        }
                        items.push(Item::Aggregate(agg, self.alias()?))
                    } else if let Some(window) = self.ranking_window()? {
                        items.push(Item::Window(window, self.alias()?))
                    } else {
                        items.push(Item::Expression(self.expr(0, 0)?, self.alias()?))
                    }
                    if !distinct {
                        for input in &mut self.inputs[start..] {
                            input.projected = Some(items.len() - 1);
                        }
                    }
                    if !self.eat(Token::Comma) {
                        break;
                    }
                }
                let projection_end = self.inputs.len();
                let sources = self.parse_from_clause(depth)?;
                let filter_start = self.inputs.len();
                let filter = self.filter()?;
                let filter_end = self.inputs.len();
                let sources = match (leading.is_empty(), sources.is_empty()) {
                    (true, _) => sources,
                    (false, true) => leading,
                    (false, false) => return Err("duplicate FROM clause".into()),
                };
                let group = if self.keyword("group") {
                    self.require("by")?;
                    Some(self.expr(0, 0)?)
                } else {
                    None
                };
                // Until binding resolves aliases, conservatively retain inputs
                // whose alias occurs in the QUALIFY predicate.
                let mut references = vec![];
                if self.at_keyword(0, "qualify") {
                    for (index, input) in self.inputs.iter().enumerate().skip(projection_start) {
                        if let Some(slot) = input.projected
                            && let Some(alias) = items[slot].alias()
                            && let Some(pos) = self.tokens.as_slice().iter().position(|token| {
                                matches!(token, Token::Word(w) if w.value.eq_ignore_ascii_case(alias))
                            })
                        {
                            references.push((index, self.tokens.len() - pos));
                        }
                    }
                }
                let qualify = self.qualify()?;
                for (index, remaining) in references {
                    if remaining > self.tokens.len() {
                        self.inputs[index].projected = None;
                    }
                }
                // Evaluate a scalar WHERE input before SELECT inputs. A folded
                // false predicate skips this term's projections, not its siblings.
                let predicate = &self.inputs[filter_start..filter_end];
                let scalar_filter = !predicate.is_empty()
                    && predicate.iter().all(membership::Input::is_scalar)
                    && matches!(filter, Some(Expr::Scalar(_) | Expr::And(..)));
                let rejected = filter.as_ref().is_some_and(|expr| {
                    membership::Input::folded_predicate(expr, predicate) == Some(false)
                }) || matches!(sources.as_slice(), [source] if source.joins.is_empty()
                    && source.first.rejects_all(filter.as_ref()));
                if rejected
                    && (group.is_some()
                        || !items.iter().any(|item| matches!(item, Item::Aggregate(..))))
                {
                    for input in &mut self.inputs[projection_start..projection_end] {
                        input.unused = true;
                    }
                }
                for input in &mut self.inputs[projection_start..projection_end] {
                    input.set_fallback_scope(terms.len());
                }
                for input in &mut self.inputs[filter_start..filter_end] {
                    input.set_fallback_scope(terms.len());
                }
                if scalar_filter {
                    self.inputs[projection_start..filter_end]
                        .rotate_right(filter_end - filter_start);
                }
                terms.push(Term::Select {
                    distinct,
                    items,
                    sources,
                    filter,
                    group,
                    qualify,
                });
            }
            if terms.len() == 1 {
                anchor_inputs = self.inputs.len() - start;
            }
            if !self.keyword("union") {
                break;
            }
            self.require("all")?;
        }
        let mut order = vec![];
        let mut sort_exprs = vec![];
        let sort_start = self.inputs.len();
        if self.keyword("order") {
            self.require("by")?;
            loop {
                let column = if order.is_empty() && self.keyword("all") {
                    SortColumn::All
                } else {
                    match self.expr(0, 0)? {
                        Expr::Column(None, name) => SortColumn::Name(name),
                        Expr::Literal(value) => SortColumn::Position(
                            value
                                .integer()
                                .and_then(|n| usize::try_from(n).ok())
                                .ok_or("expected nonnegative ORDER BY position")?,
                        ),
                        expr => {
                            if let Some(key) = expr.nextval_key()
                                && let [Term::Select { items, .. }] = terms.as_slice()
                                && let Some(i) = items.iter().rposition(|item| {
                                    matches!(item, Item::Expression(x, _) if x.nextval_key() == Some(key))
                                })
                                && !items[..i].iter().any(|item| matches!(item, Item::Star | Item::QualifiedStar(_)))
                            {
                                SortColumn::Position(i + 1)
                            } else {
                                sort_exprs.push(expr);
                                SortColumn::Expression(sort_exprs.len() - 1)
                            }
                        }
                    }
                };
                let all = matches!(column, SortColumn::All);
                order.push(self.sort_key(column)?);
                if all || !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        // Hidden keys follow visible items. An outer EXISTS can discard
        // the entire inner ordering, including its scalar subqueries.
        if let [Term::Select { items, .. }] = terms.as_slice() {
            for input in &mut self.inputs[sort_start..] {
                input.projected = Some(items.len());
            }
        }
        let mut limit = None;
        let mut offset = None;
        loop {
            if limit.is_none() && self.keyword("limit") {
                limit = Some(self.row_count()?);
            } else if limit.is_none() && self.keyword("fetch") {
                limit = Some(self.fetch_count()?);
            } else if offset.is_none() && self.keyword("offset") {
                offset = Some(self.row_count()?);
                self.row_unit();
            } else {
                break;
            }
        }
        if terms.len() > 1
            && limit
                .iter()
                .chain(&offset)
                .any(|count| matches!(count, RowCount::Expression(expr) if !expr.1.is_empty()))
        {
            self.bind_error = Some("Subquery in LIMIT/OFFSET not supported in set operation");
        }
        self.query_depth = previous_depth;
        Ok(Query {
            settings: None,
            ctes: ctes.into(),
            inputs: self.inputs.split_off(start).into(),
            anchor_inputs,
            membership: self.outer_depth > 0,
            terms,
            order,
            sort_exprs,
            limit,
            offset,
        })
    }
    fn sort_key<C>(&mut self, column: C) -> Result<SortKey<C>> {
        let descending = !self.keyword("asc") && self.keyword("desc");
        let null_order = if !self.keyword("nulls") {
            NullPlacement::Session(self.current_null_order.get_or_insert_default().clone())
        } else if self.keyword("first") {
            NullPlacement::Explicit(true)
        } else {
            self.require("last")?;
            NullPlacement::Explicit(false)
        };
        Ok(SortKey {
            column,
            descending,
            null_order,
        })
    }
    fn row_unit(&mut self) -> bool {
        self.keyword("row") || self.keyword("rows")
    }
    fn fetch_count(&mut self) -> Result<RowCount> {
        if !self.keyword("first") {
            self.require("next")?;
        }
        let count = if self.row_unit() {
            RowCount::Literal(1)
        } else {
            let count = self.row_count()?;
            if !self.row_unit() {
                return Err("expected ROW or ROWS".into());
            }
            count
        };
        self.require("only")?;
        Ok(count)
    }
    fn row_count(&mut self) -> Result<RowCount> {
        // Bare row counts can be wider than the engine's INT.
        if matches!(self.peek(), Token::Number(n, false) if n.parse::<i64>().is_ok_and(|n| n > i64::from(i32::MAX)))
        {
            self.nonnegative_integer().map(RowCount::Literal)
        } else {
            let start = self.inputs.len();
            let expr = self.expr(0, 0)?;
            Ok(RowCount::Expression(Box::new((
                expr,
                self.inputs.split_off(start),
            ))))
        }
    }
    fn nonnegative_integer(&mut self) -> Result<usize> {
        if let Some(Token::Number(n, false)) = self.tokens.next()
            && let Ok(n) = n.parse::<i64>()
            && n >= 0
        {
            // A larger count already exceeds any materializable result on 32-bit.
            return Ok(usize::try_from(n).unwrap_or(usize::MAX));
        }
        Err("expected nonnegative integer".into())
    }
    fn values(&mut self) -> Result<Term> {
        let mut rows = vec![];
        loop {
            self.expect(Token::LParen)?;
            let mut row = vec![];
            loop {
                row.push(if self.keyword("default") {
                    None
                } else {
                    Some(self.expr(0, 0)?)
                });
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
            rows.push(row);
            if !matches!(self.tokens.as_slice(), [Token::Comma, Token::LParen, ..]) {
                break;
            }
            self.tokens.next();
        }
        Ok(Term::Values(rows))
    }
    fn join_condition(&mut self, kind: Join) -> Result<Condition> {
        Ok(if kind == Join::Cross {
            Condition::Cross
        } else if self.keyword("using") {
            self.expect(Token::LParen)?;
            let mut keys = vec![];
            let mut seen = HashSet::new();
            loop {
                let key = self.ident()?;
                if seen.insert(key.clone()) {
                    keys.push(key);
                }
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
            Condition::Using(keys)
        } else {
            self.require("on")?;
            Condition::On(self.expr(0, 0)?)
        })
    }
    fn join_kind(&mut self) -> Result<Option<Join>> {
        if self.keyword("join") {
            return Ok(Some(Join::Inner));
        }
        for (keyword, kind) in [
            ("cross", Join::Cross),
            ("inner", Join::Inner),
            ("left", Join::Left),
            ("right", Join::Right),
            ("full", Join::Full),
            ("semi", Join::Semi),
            ("anti", Join::Anti),
        ] {
            if self.keyword(keyword) {
                if matches!(kind, Join::Left | Join::Right | Join::Full) {
                    self.keyword("outer");
                }
                self.require("join")?;
                return Ok(Some(kind));
            }
        }
        Ok(None)
    }
    fn parse_from_clause(&mut self, depth: u8) -> Result<Vec<FromItem>> {
        self.parse_sources("from", depth)
    }
    fn parse_sources(&mut self, keyword: &str, depth: u8) -> Result<Vec<FromItem>> {
        let mut sources = vec![];
        if self.keyword(keyword) {
            loop {
                let first = self.source(depth)?;
                let mut joins = vec![];
                loop {
                    let natural = self.keyword("natural");
                    let Some(kind) = self.join_kind()? else {
                        if natural {
                            return Err("expected JOIN after NATURAL".into());
                        }
                        break;
                    };
                    let right = self.source(depth)?;
                    let condition = if natural {
                        if kind == Join::Cross {
                            return Err("NATURAL CROSS JOIN is not supported".into());
                        }
                        Condition::Natural
                    } else {
                        self.join_condition(kind)?
                    };
                    joins.push((kind, right, condition));
                }
                sources.push(FromItem { first, joins });
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        Ok(sources)
    }
    fn source(&mut self, depth: u8) -> Result<Source> {
        let relation = if self.eat(Token::LParen) {
            let q = self.query(depth + 1)?;
            self.expect(Token::RParen)?;
            Relation::Derived(q)
        } else if self.function("sql_tokenize") {
            let inputs = self.inputs.len();
            let sql = self.expr(0, 0)?;
            self.expect(Token::RParen)?;
            if self.inputs.len() != inputs {
                return Err("Table function cannot contain subqueries".into());
            }
            Relation::Tokenize(Box::new(sql))
        } else if self.function("sql_auto_complete") {
            Relation::Autocomplete(Box::new(self.autocomplete_args()?))
        } else if self.function("pragma_database_size") {
            self.expect(Token::RParen)?;
            Relation::DatabaseSize
        } else if let Some(kind) = [RangeKind::Range, RangeKind::GenerateSeries]
            .into_iter()
            .find(|kind| self.function(kind.name()))
        {
            let mut args = vec![self.expr(0, 0)?];
            while args.len() < 3 && self.eat(Token::Comma) {
                args.push(self.expr(0, 0)?);
            }
            self.expect(Token::RParen)?;
            Relation::Range(kind, args, None)
        } else if self.function("read_csv") || self.function("read_csv_auto") {
            Relation::Csv(Box::new(self.csv_scan()?))
        } else if self.keyword("values") {
            Relation::Derived(Query {
                terms: vec![self.values()?],
                membership: self.outer_depth > 0,
                ..Query::default()
            })
        } else {
            Relation::Table(self.ident()?)
        };
        let alias = self.table_alias()?;
        let columns = if alias.is_some() {
            self.column_aliases()?
        } else {
            vec![]
        };
        Ok(Source {
            relation,
            alias,
            columns,
        })
    }
    fn column_aliases(&mut self) -> Result<Vec<String>> {
        let mut columns = vec![];
        if self.eat(Token::LParen) {
            loop {
                columns.push(self.ident()?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        }
        Ok(columns)
    }
}

const MAX_TOP_N: usize = 64;

fn page_indices(
    len: usize,
    offset: usize,
    limit: usize,
    compare: impl Fn(&usize, &usize) -> std::cmp::Ordering,
) -> Vec<usize> {
    if offset >= len || limit == 0 {
        return vec![];
    }
    let end = offset.saturating_add(limit).min(len);
    if end <= MAX_TOP_N {
        let mut best: Vec<_> = (0..end).collect();
        best.sort_unstable_by(&compare);
        for i in end..len {
            if compare(&i, &best[end - 1]).is_lt() {
                let pos = if compare(&i, &best[0]).is_lt() {
                    0
                } else {
                    best.partition_point(|j| compare(j, &i).is_lt())
                };
                best.copy_within(pos..end - 1, pos + 1);
                best[pos] = i;
            }
        }
        best.drain(..offset);
        return best;
    }

    // Deep pages need only two partition boundaries, not a fully sorted prefix.
    let mut indices: Vec<_> = (0..len).collect();
    if end < len {
        indices.select_nth_unstable_by(end, &compare);
    }
    indices[..end].select_nth_unstable_by(offset, &compare);
    let page = &mut indices[offset..end];
    page.sort_unstable_by(compare);
    page.to_vec()
}

fn order_by<'a>(
    order: &'a [SortKey],
    hidden_group: Option<&str>,
    branches: &[Vec<String>],
    untyped: &[super::Row],
    types: &[Type],
) -> Result<impl Fn(&super::Row, &super::Row) -> std::cmp::Ordering + use<'a>> {
    let mut keys = vec![];
    for key in order {
        for slot in key.resolve(branches, hidden_group)? {
            // VALUES and UNION ALL may mix incomparable types.
            let mut sample = None;
            for value in untyped
                .iter()
                .map(|row| &row[slot])
                .filter(|v| **v != Value::Null)
            {
                value.compare(sample.get_or_insert(value))?;
            }
            keys.push((slot, key, types[slot]));
        }
    }
    Ok(move |a: &super::Row, b: &super::Row| {
        for &(slot, key, ty) in &keys {
            let ord = key.compare_as(&a[slot], &b[slot], ty);
            if !ord.is_eq() {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    })
}

fn top_n<T>(
    mut rows: impl Iterator<Item = T>,
    k: usize,
    compare: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Vec<T> {
    if k == 0 {
        return vec![];
    }
    let mut best: Vec<_> = rows.by_ref().take(k).collect();
    best.sort_by(&compare);
    for row in rows {
        if compare(&row, &best[k - 1]).is_lt() {
            // Insert after existing ties to retain the input order.
            let pos = best.partition_point(|r| !compare(&row, r).is_lt());
            best[pos..].rotate_right(1);
            best[pos] = row;
        }
    }
    best
}

impl Query {
    // Grouped branches share the enclosing ORDER BY, including across UNION.
    fn has_dynamic_page(&self) -> bool {
        self.limit
            .iter()
            .chain(&self.offset)
            .any(RowCount::is_dynamic)
            || self
                .terms
                .iter()
                .any(|term| matches!(term, Term::Grouped(q) if q.has_dynamic_page()))
    }

    fn guaranteed_empty(&self) -> bool {
        if matches!(&self.limit, Some(RowCount::Expression(x)) if matches!(x.0, Expr::Literal(Value::Int(0))))
        {
            return true;
        }
        // A global aggregate still produces a row over empty input.
        matches!(self.terms.as_slice(), [Term::Select {filter: Some(filter), group, items, ..}]
            if filter.constant_filter() == Some(false)
                && (group.is_some() || !items.iter().any(|item| matches!(item, Item::Aggregate(..)))))
    }

    fn direct_scan(terms: &mut [Term]) -> Option<&mut Relation> {
        if let [
            Term::Select {
                distinct: false,
                items,
                sources,
                filter: None,
                group: None,
                qualify: None,
            },
        ] = terms
            && matches!(items.as_slice(), [Item::Star])
            && let [from] = sources.as_mut_slice()
            && from.joins.is_empty()
            && from.first.columns.is_empty()
        {
            Some(&mut from.first.relation)
        } else {
            None
        }
    }
}

// Preserve exact integers until the destination cast unless a predicate or
// a VALUES column with string literals needs a common type before sorting.
fn coerce_input_rows(
    types: &[Type],
    rows: &mut [super::Row],
    membership: bool,
    numeric_strings: &[bool],
) -> Result<()> {
    for (i, &ty) in types.iter().enumerate() {
        if membership && ty == Type::Mixed {
            return Err("incompatible IN input types".into());
        }
        if membership || numeric_strings.get(i) == Some(&true) || ty.integer() {
            for row in rows.iter_mut() {
                if row[i].ty() != ty {
                    row[i] = membership::coerce(std::mem::replace(&mut row[i], Value::Null), ty)?;
                }
            }
        }
    }
    Ok(())
}

impl Catalog {
    // Page a simple column projection by row index, cloning only the winners.
    fn projected_page(&self, q: &Query, offset: usize, limit: usize) -> Option<Table> {
        let [
            Term::Select {
                distinct: false,
                items,
                sources,
                filter: None,
                group: None,
                qualify: None,
            },
        ] = q.terms.as_slice()
        else {
            return None;
        };
        let [from] = sources.as_slice() else {
            return None;
        };
        let Relation::Table(name) = &from.first.relation else {
            return None;
        };
        if !from.joins.is_empty() || !from.first.columns.is_empty() {
            return None;
        }
        let stored = self.tables.get(name)?;
        if stored.batch.is_some() {
            return None;
        }
        let table = &stored.table;
        let rows = &table.data.rows;
        if rows.len() > MAX_PRODUCT_ROWS {
            return None;
        }
        let mut names = vec![];
        let mut slots = vec![];
        for item in items {
            let Item::Expression(Expr::Column(None, column), None) = item else {
                return None;
            };
            let mut matches = table
                .data
                .names
                .iter()
                .enumerate()
                .filter(|(_, n)| *n == column);
            let (slot, _) = matches.next()?;
            if matches.next().is_some() || table.types[slot] == Type::Mixed {
                return None;
            }
            names.push(column.clone());
            slots.push(slot);
        }
        let mut keys = vec![];
        for key in &q.order {
            for i in key.resolve(std::slice::from_ref(&names), None).ok()? {
                if table.types[slots[i]] == Type::TextList {
                    return None;
                }
                keys.push((slots[i], key));
            }
        }
        let page = page_indices(rows.len(), offset, limit, |&a, &b| {
            for &(i, key) in &keys {
                let ord = key.compare_as(&rows[a][i], &rows[b][i], table.types[i]);
                if !ord.is_eq() {
                    return ord;
                }
            }
            // Preserve input order across unstable partitions, including boundary ties.
            a.cmp(&b)
        });
        let types = slots.iter().map(|&i| table.types[i]).collect();
        let rows = page
            .iter()
            .map(|&i| slots.iter().map(|&j| rows[i][j].clone()).collect())
            .collect();
        Some(Table {
            types,
            data: Output { names, rows },
        })
    }
    pub(super) fn run(
        &mut self,
        mut stmt: Statement,
        temporary: &mut super::sequence::Registry,
        mut pending: Option<&mut Option<PendingAppend>>,
    ) -> Result<Output> {
        if let Some(slot) = &mut pending
            && let Some(mut batch) = slot.take()
        {
            match stmt {
                Statement::Mutate(name, change, inputs)
                    if inputs.is_empty() && batch.accepts(&name, &change) =>
                {
                    let ddl = matches!(change, Mutation::DropColumn(_));
                    let output = batch.stage(self, change)?;
                    if ddl {
                        self.schema_version = Arc::new(());
                    }
                    **slot = Some(batch);
                    return Ok(output);
                }
                _ => batch.flush(self)?,
            }
        }
        if let Statement::Insert(name, _, q, _, None, _) = &mut stmt
            && q.limit.is_none()
            && q.offset.is_none()
            && let Some(Relation::Range(_, _, spare)) = Query::direct_scan(&mut q.terms)
            && let Some(table) = self.tables.get(name)
            && !table.table.data.rows.is_empty()
        {
            let rows = &table.table.data.rows;
            // Copy-on-write clones the rows, not their spare capacity.
            *spare = Some(if Arc::strong_count(table) == 1 {
                rows.capacity() - rows.len()
            } else {
                0
            });
        }
        match stmt {
            Statement::Sequence(ddl) => self.sequence_ddl(temporary, ddl)?,
            Statement::Threads(value) => self.threads.set(value)?,
            Statement::Read(q) => return Ok(self.query(q)?.data),
            Statement::CreateAs(display_name, q, mode) => {
                let mut result = Output {
                    names: vec!["Count".into()],
                    rows: vec![],
                };
                let name = display_name.to_ascii_lowercase();
                if mode != CreateMode::Replace && self.tables.contains_key(&name) {
                    if mode == CreateMode::Ignore {
                        // DuckDB binds a skipped CTAS but does not execute its source.
                        let mut scope = self.clone();
                        scope.schema_only = true;
                        scope.query(q)?;
                        return Ok(result);
                    }
                    return Err(format!("table {name} already exists"));
                }
                let aliases = q.declared_aliases(self);
                let mut table = self.query(q)?;
                let mut seen = HashSet::new();
                for col in &table.data.names {
                    if !seen.insert(col) {
                        return Err(format!("duplicate column {col}"));
                    }
                }
                for ty in &mut table.types {
                    match ty {
                        Type::Null => *ty = Type::Int,
                        Type::Mixed => return Err("unsupported mixed column types".into()),
                        _ => {}
                    }
                }
                for name in &mut table.data.names {
                    if let Some(alias) = aliases.get(name) {
                        name.clone_from(alias);
                    }
                }
                Table::cast_rows(&table.types, &mut table.data.rows)?;
                let count = i64::try_from(table.data.rows.len())
                    .map_err(|_| "created row count out of range")?;
                result.rows.push(vec![Value::BigInt(count)]);
                let defaults =
                    vec![(Arc::new(Expr::Literal(Value::Null)), None); table.types.len()];
                self.tables.insert(
                    name,
                    Arc::new(StoredTable::new(display_name, table, defaults)),
                );
                self.schema_version = Arc::new(());
                return Ok(result);
            }
            Statement::Create(display_name, mode, names, types, defaults, constraints) => {
                let name = display_name.to_ascii_lowercase();
                if mode != CreateMode::Replace && self.tables.contains_key(&name) {
                    return Err(format!("table {name} already exists"));
                }
                let defaults = defaults
                    .into_iter()
                    .zip(&types)
                    .map(|(expr, ty)| mutation::default_value(expr, *ty, self.checkpoint.is_some()))
                    .collect::<Result<_>>()?;
                let table = Table {
                    types,
                    data: Output {
                        names,
                        rows: vec![],
                    },
                };
                let mut stored = StoredTable::new(display_name, table, defaults);
                for def in constraints {
                    stored.add_constraint(def)?;
                }
                self.tables.insert(name, Arc::new(stored));
                self.schema_version = Arc::new(());
            }
            Statement::Mutate(name, change, inputs) => {
                for input in inputs {
                    input.materialize(self, self)?;
                }
                let ddl = !matches!(change, Mutation::Update { .. } | Mutation::Delete { .. })
                    && self.tables.contains_key(&name);
                let result = self.mutate(name, change)?;
                if ddl {
                    self.schema_version = Arc::new(());
                }
                return Ok(result);
            }
            Statement::Insert(name, columns, q, alias, conflict, returning) => {
                if q.ctes.is_empty()
                    && columns.is_none()
                    && conflict.is_none()
                    && returning.is_empty()
                    && let Some(output) = self.compact_insert(&name, &q, temporary)?
                {
                    return Ok(output);
                }
                let target = self
                    .tables
                    .get(&name)
                    .ok_or_else(|| format!("unknown table {name}"))?;
                let slots = target.insert_slots(columns)?;
                let bound = self.insert_defaults(&target.defaults, temporary)?;
                let defaults = slots.iter().map(|&i| bound[i].as_ref()).collect::<Vec<_>>();
                let data = self
                    .scoped_query(q, self, Destination::Insert(&defaults), None)?
                    .data;
                let mutation::PreparedInsert {
                    rows,
                    updates,
                    output,
                } = target.prepare_insert(
                    &bound,
                    alias.as_deref().unwrap_or(&name),
                    slots,
                    data,
                    conflict,
                    returning,
                )?;
                let table = self.tables.get_mut(&name).unwrap();
                if rows.is_empty() && updates.is_empty() {
                    return Ok(output);
                }
                // Compact tables have no constraints or conflict targets. Validate
                // the entire insert before allocating or replacing stored rows.
                if table.batch.is_some() {
                    Arc::make_mut(table).expand(rows.len())?;
                }
                if let Some(slot) = pending
                    && updates.is_empty()
                    && table.can_buffer_append()
                    && Arc::strong_count(table) > 1
                {
                    *slot = Some(PendingAppend::new(name, rows));
                } else {
                    let table = Arc::make_mut(table);
                    table.append(rows)?;
                    if !updates.is_empty() {
                        table.apply_upsert_updates(updates);
                    }
                }
                return Ok(output);
            }
        }
        Ok(Output::default())
    }
    pub(super) fn query(&self, q: Query) -> Result<Table> {
        self.scoped_query(q, self, Destination::Read, None)
    }

    fn scoped_query(
        &self,
        q: Query,
        catalog: &Catalog,
        destination: Destination<'_>,
        outer_aliases: Option<&mut Vec<Vec<String>>>,
    ) -> Result<Table> {
        self.query_with_branches(q, catalog, destination, outer_aliases, &mut Vec::new())
    }

    fn query_with_branches(
        &self,
        mut q: Query,
        catalog: &Catalog,
        destination: Destination<'_>,
        outer_aliases: Option<&mut Vec<Vec<String>>>,
        branch_ends: &mut Vec<usize>,
    ) -> Result<Table> {
        if !self.schema_only && q.guaranteed_empty() {
            let mut scope = self.clone();
            scope.schema_only = true;
            return scope.scoped_query(q, catalog, destination, outer_aliases);
        }
        if !q.ctes.is_empty() {
            if !self.schema_only && q.ctes.iter().any(|cte| cte.has_sequence) {
                // Bind the consumer before a materialized CTE advances a sequence.
                let mut scope = self.clone();
                scope.schema_only = true;
                if let Some(count) = &q.limit
                    && !count.is_dynamic()
                {
                    let limit = count.clone().count(usize::MAX, self)?;
                    if limit == 0 {
                        return scope.scoped_query(q, catalog, destination, outer_aliases);
                    }
                    q.limit = Some(RowCount::Literal(limit));
                }
                scope.scoped_query(q.clone(), catalog, destination.clone(), None)?;
            }
            return self.with_scope(&mut q, catalog)?.query_with_branches(
                q,
                catalog,
                destination,
                outer_aliases,
                branch_ends,
            );
        }
        let defaults = match &destination {
            Destination::Insert(values) => Some(*values),
            _ => None,
        };
        let paginated = q.limit.is_some() || q.offset.is_some();
        // Bind before a row count (including its subqueries) can change
        // sequence state, or a derived source can run before QUALIFY fails.
        if !self.schema_only
            && (q.has_dynamic_page()
                || q.terms.iter().any(|term| {
                    matches!(term,
                        Term::Select { items, qualify: Some(_), .. } if items.iter().any(|item|
                            matches!(item, Item::Expression(expr, Some(_)) if expr.has_sequence()))
                    )
                }))
        {
            let mut scope = self.clone();
            scope.schema_only = true;
            scope.scoped_query(
                q.clone(),
                catalog,
                defaults.map_or(Destination::Read, Destination::Insert),
                None,
            )?;
        }
        // Only a foldable zero can discard the input plan. Runtime counts
        // apply to the rows produced by it, even when they turn out to be zero.
        let mut limit = RowCount::fold(&mut q.limit, usize::MAX, self, catalog)?;
        let mut offset = RowCount::fold(&mut q.offset, 0, self, catalog)?.unwrap_or(0);
        if limit == Some(0) && !self.schema_only {
            let mut scope = self.clone();
            scope.schema_only = true;
            return scope.scoped_query(q, catalog, destination, outer_aliases);
        }
        for count in q.limit.iter_mut().chain(&mut q.offset) {
            count.materialize_inputs(self, catalog)?;
        }
        let (required, needs_order) = match destination {
            Destination::Exists {
                mut keys,
                needs_order,
            } if q.terms.len() == 1 => {
                // Outer ordering supersedes an inner sort unless it selects a page.
                // The inner ORDER BY still binds even if its keys are not evaluated.
                let needs_order = needs_order || paginated;
                if needs_order {
                    keys.extend(&q.order);
                }
                (Some(keys), needs_order && q.order.is_empty())
            }
            _ => (None, false),
        };
        let mut deferred = HashMap::<usize, Vec<_>>::new();
        for mut input in std::mem::take(&mut q.inputs) {
            if let (Some(keys), Some(index), [Term::Select { items, .. }]) =
                (&required, input.projected, q.terms.as_slice())
            {
                if index == items.len() {
                    input.unused |= !keys
                        .iter()
                        .any(|key| matches!(key.column, SortColumn::Expression(_)));
                } else {
                    let alias = items[index].alias();
                    // A preceding wildcard can shift the output ordinal.
                    let shifted = items[..index]
                        .iter()
                        .any(|item| matches!(item, Item::Star | Item::QualifiedStar(_)));
                    let ordered = keys.iter().any(|key| match &key.column {
                        SortColumn::All => true,
                        // Only explicit aliases can be referenced inside a scalar key.
                        SortColumn::Expression(i) => {
                            alias.is_some_and(|a| q.sort_exprs[*i].references_alias(a))
                        }
                        SortColumn::Position(n) => *n == index + 1 || (shifted && *n > index),
                        SortColumn::Name(name) => alias.map_or_else(
                            || shifted || *name == format!("expr{index}"),
                            |a| a.eq_ignore_ascii_case(name),
                        ),
                    });
                    input.unused |= !ordered;
                }
            }
            // A later COALESCE column can widen an otherwise unused scalar.
            // Resolve its type against the scanned source before binding SELECT.
            if let Some(term) = input.fallback_scope() {
                deferred.entry(term).or_default().push(input);
            } else {
                input.materialize(self, catalog)?;
            }
        }
        if !q.sort_exprs.is_empty() && !matches!(q.terms.as_slice(), [Term::Select { .. }]) {
            return Err("ORDER BY expressions require a single SELECT".into());
        }
        if !self.schema_only
            && q.order.is_empty()
            && let Some(n @ 0..=MAX_PRODUCT_ROWS) = limit
            && let Some(Relation::Table(name)) = Query::direct_scan(&mut q.terms)
            && let Some(stored) = self.tables.get(name)
        {
            if let Some(count) = q.offset {
                offset = count.count(0, self)?;
            }
            if stored.batch.is_some() {
                return stored.page(offset, n);
            }
            let table = &stored.table;
            let rows = table.data.rows.get(offset..).unwrap_or_default();
            return Ok(Table {
                types: table.types.clone(),
                data: Output {
                    names: table.data.names.clone(),
                    rows: copy_scan(&rows[..n.min(rows.len())])
                        .map_err(|_| "not enough memory for scan")?,
                },
            });
        }
        if q.sort_exprs.is_empty()
            && !self.schema_only
            && q.offset.is_none()
            && let Some(n @ 1..=MAX_TOP_N) = limit
            && !q.order.is_empty()
            && let Some(page) = self.projected_page(&q, offset, n)
        {
            return Ok(page);
        }
        // A bounded sort must keep the skipped prefix.
        let prefix = limit.map(|n| n.saturating_add(offset));
        // Stored columns are already cast. For a direct scan, keep references
        // to the winners instead of cloning the table before sorting it.
        if q.sort_exprs.is_empty()
            && !self.schema_only
            && q.offset.is_none()
            && let Some(k @ 0..=MAX_TOP_N) = prefix
            && !q.order.is_empty()
            && let Some(Relation::Table(name)) = Query::direct_scan(&mut q.terms)
            && let Some(stored) = self.tables.get(name)
            // Unlike physical tables, CTEs can retain incompatible VALUES.
            && !stored.table.types.contains(&Type::Mixed)
        {
            let table = stored.scan_table(false)?;
            let rows = &table.data.rows;
            if rows.len() > MAX_PRODUCT_ROWS {
                return Err("cross product limit".into());
            }
            let compare = order_by(
                &q.order,
                None,
                std::slice::from_ref(&table.data.names),
                &[],
                &table.types,
            )?;
            return Ok(Table {
                types: table.types.clone(),
                data: Output {
                    names: table.data.names.clone(),
                    rows: top_n(rows.iter(), k, |a, b| compare(a, b))
                        .into_iter()
                        .skip(offset)
                        .cloned()
                        .collect(),
                },
            });
        }
        let mut result = Output::default();
        let mut types: Vec<Type> = vec![];
        let mut branches: Vec<Vec<String>> = vec![];
        let mut grouped_aliases = vec![];
        let mut hidden_group = None;
        let union = q.terms.len() > 1;
        let unordered = q.settings.as_ref().is_some_and(|s| {
            !s.get()
                .expect("statement initialized")
                .preserve_insertion_order
        });
        let mut has_distinct = false;
        let standalone = defaults.is_none() && !union && !q.membership;
        let streaming = !union && q.order.is_empty() && (q.limit.is_some() || q.offset.is_some());
        let sequence_page = limit
            .filter(|_| !union && q.order.is_empty() && !streaming)
            .map(|n| (n, offset));
        let zero_limit = limit == Some(0);
        let mut resolve_page = || -> Result<usize> {
            if let Some(count) = q.limit.take() {
                limit = Some(count.count(usize::MAX, self)?);
            }
            if let Some(count) = q.offset.take() {
                offset = count.count(0, self)?;
            }
            Ok(match limit {
                Some(0) => 0,
                Some(n) => n.saturating_add(offset),
                None => usize::MAX,
            })
        };
        for (index, term) in q.terms.into_iter().enumerate() {
            let Table {
                types: branch_types,
                data,
            } = match term {
                Term::Grouped(query) => {
                    let inner = match &required {
                        Some(keys) => Destination::Exists {
                            keys: keys.clone(),
                            needs_order,
                        },
                        None => Destination::Read,
                    };
                    self.scoped_query(*query, catalog, inner, Some(&mut grouped_aliases))?
                }
                Term::ShowTables => catalog.show_tables(),
                Term::Describe(name) => catalog.describe(&name)?,
                Term::Values(mut rows) => {
                    let width = rows[0].len();
                    // VALUES starts from SQLNULL, so even the first literal resolves to a type.
                    let mut types = vec![Type::Null; width];
                    // Track the ordered type from the first row: a string can appear
                    // after several numeric rows, or before the final widening.
                    let mut ordered = vec![Type::Null; width];
                    let mut numeric_strings = vec![false; width];
                    let mut has_text = vec![false; width];
                    let default_at = |i: usize| {
                        defaults
                            .filter(|_| !union)
                            .and_then(|d| d.get(i))
                            .copied()
                            .ok_or("DEFAULT requires direct INSERT VALUES")
                    };
                    for row in &mut rows {
                        if row.len() != width {
                            return Err("inconsistent VALUES width".into());
                        }
                        for (i, expr) in row.iter_mut().enumerate() {
                            let expr: &Expr = if let Some(x) = expr {
                                x.bind(&[], &[])?;
                                x
                            } else {
                                default_at(i)?
                            };
                            let inferred = super::InferredType::of(expr, &[]);
                            let next = inferred.resolve();
                            if standalone {
                                has_text[i] |= next == Type::Text;
                                numeric_strings[i] |=
                                    next.integer() || matches!(next, Type::Float | Type::Double);
                            }
                            if standalone || q.membership {
                                ordered[i] = membership::values_type(ordered[i], next, expr);
                            }
                            types[i] = super::InferredType::Typed(types[i])
                                .combine(inferred)
                                .resolve();
                        }
                    }
                    for i in 0..width {
                        numeric_strings[i] &= has_text[i];
                        if numeric_strings[i] && ordered[i] == Type::Mixed {
                            return Err("incompatible VALUES input types".into());
                        }
                        if q.membership || numeric_strings[i] {
                            types[i] = ordered[i];
                        }
                    }
                    let mut data = Output {
                        names: (0..width).map(|i| format!("col{i}")).collect(),
                        rows: vec![],
                    };
                    if !self.schema_only && (!standalone || !zero_limit) {
                        for row in rows {
                            data.rows.push(
                                row.iter()
                                    .enumerate()
                                    .map(|(i, x)| {
                                        x.as_ref().map_or_else(|| default_at(i), Ok)?.eval(&[])
                                    })
                                    .collect::<Result<_>>()?,
                            );
                        }
                    }
                    // Cast to the final width before sorting. Ordinary UNION combines
                    // branch types first; IN resolves each branch independently.
                    if !union || q.membership {
                        coerce_input_rows(&types, &mut data.rows, q.membership, &numeric_strings)?;
                    }
                    Table { types, data }
                }
                Term::Select {
                    distinct,
                    items,
                    sources,
                    filter,
                    group,
                    qualify,
                } => {
                    let projection = if let Some(keys) = &required
                        && (!distinct || !q.sort_exprs.is_empty())
                    {
                        Projection::Exists {
                            order: keys,
                            distinct,
                        }
                    } else {
                        // DISTINCT only determines its contribution after deduplication.
                        Projection::All {
                            prior_rows: if distinct { 0 } else { result.rows.len() },
                        }
                    };
                    let mut table = self.select(
                        items,
                        sources,
                        filter,
                        group,
                        qualify,
                        SelectProjection {
                            catalog,
                            hidden_group: &mut hidden_group,
                            mode: projection,
                            sequence_page: sequence_page.filter(|_| !distinct),
                            runtime_end: if streaming && !distinct {
                                Some(&mut resolve_page)
                            } else {
                                None
                            },
                            order: if union { &[] } else { &q.order },
                            sort_exprs: &mut q.sort_exprs,
                            deferred: deferred.remove(&index).unwrap_or_default(),
                        },
                    )?;
                    if distinct {
                        has_distinct = true;
                        let mut seen = HashSet::new();
                        let width = table.data.names.len();
                        table.data.rows.retain(|row| {
                            seen.insert(
                                row.iter()
                                    .take(width)
                                    .zip(&table.types)
                                    .map(|(value, &ty)| GroupKey::typed(value, ty))
                                    .collect::<Vec<_>>(),
                            )
                        });
                    }
                    table
                }
            };
            if union {
                check_union_size(result.rows.len(), data.rows.len())?;
            }
            if branches
                .first()
                .is_some_and(|names| names.len() != data.names.len())
            {
                return Err("UNION width mismatch".into());
            }
            if branches.is_empty() {
                types = branch_types;
            } else {
                for (ty, other) in types.iter_mut().zip(branch_types) {
                    *ty = if q.membership {
                        membership::union_type(*ty, other)
                    } else {
                        ty.common(other)
                    };
                }
            }
            // UNION ALL concatenates streams, not their partial vectors.
            if union && q.order.is_empty() && index > 0 {
                branch_ends.push(result.rows.len());
            }
            branches.push(data.names);
            let mut rows = data.rows;
            // An unordered UNION ALL can grow the larger buffer instead of moving its rows.
            if result.rows.is_empty() || (unordered && rows.len() > result.rows.len()) {
                std::mem::swap(&mut result.rows, &mut rows);
            }
            result.rows.extend(rows);
        }
        // Parentheses preserve branch aliases for an enclosing ORDER BY.
        branches.extend(grouped_aliases);
        if union {
            coerce_input_rows(&types, &mut result.rows, q.membership, &[])?;
        }
        if !result.rows.is_empty() {
            resolve_page()?;
        }
        if !q.order.is_empty() {
            let prefix = limit.map(|n| n.saturating_add(offset));
            let compare = order_by(
                &q.order,
                hidden_group.as_deref(),
                &branches,
                &result.rows,
                &types,
            )?;
            match prefix {
                _ if offset >= result.rows.len() => {}
                Some(0) => {}
                Some(k) if k <= MAX_TOP_N && k < result.rows.len() => {
                    result.rows = top_n(result.rows.into_iter(), k, compare);
                }
                _ => result.rows.sort_by(compare),
            }
        }
        result.rows.drain(..offset.min(result.rows.len()));
        if let Some(limit) = limit {
            result.rows.truncate(limit);
        }
        branch_ends.retain_mut(|end| {
            *end = end.saturating_sub(offset);
            *end > 0 && *end < result.rows.len()
        });
        // A batch keeps each result alive, even after grouping or LIMIT drops most rows.
        if result.rows.len() < result.rows.capacity() / 2 {
            result.rows.shrink_to_fit();
        }
        result.names = branches.remove(0);
        if !q.sort_exprs.is_empty() {
            types.truncate(result.names.len());
            for row in &mut result.rows {
                row.truncate(result.names.len());
            }
        }
        if let Some(aliases) = outer_aliases {
            aliases.extend(branches);
        }
        let mut table = Table {
            types,
            data: result,
        };
        // Resolve UNION types before rounding DISTINCT results for reads.
        if has_distinct && defaults.is_none() {
            table.promote_wide_doubles()?;
        }
        Ok(table)
    }
    fn bind_filter(
        &self,
        catalog: &Catalog,
        filter: &mut Option<Expr>,
        deferred: Vec<membership::Input>,
        names: &[super::Binding],
        types: &[Type],
    ) -> Result<()> {
        for mut input in deferred {
            input.resolve_fallback(names, types)?;
            input.materialize(self, catalog)?;
        }
        if let Some(predicate) = filter {
            predicate.bind_scope(names, &mut [], 0, types.len(), types)?;
            if !self.schema_only {
                predicate.initialize_random();
            }
        }
        Ok(())
    }

    fn scan(
        &self,
        catalog: &Catalog,
        source: Source,
        filter: &mut Option<Expr>,
        destination: Destination<'_>,
        deferred: Vec<membership::Input>,
    ) -> Result<Input<'_>> {
        let mut branch_ends = Vec::new();
        let qualifier = source.qualifier().map(str::to_owned);
        let table = match source.relation {
            Relation::Table(n) => self
                .tables
                .get(&n)
                .ok_or_else(|| format!("unknown table {n}"))?
                .scan_table(self.schema_only)?,
            Relation::Derived(q) => {
                let mut table =
                    self.query_with_branches(q, catalog, destination, None, &mut branch_ends)?;
                table.promote_wide_doubles()?;
                Cow::Owned(table)
            }
            Relation::Tokenize(arg) => Cow::Owned(self.sql_tokenize(*arg)?),
            Relation::Autocomplete(arg) => Cow::Owned(catalog.autocomplete(*arg)?),
            Relation::DatabaseSize => Cow::Owned(catalog.database_size()?),
            Relation::Csv(scan) => Cow::Owned(scan.read(self)?),
            Relation::Range(kind, args, _) if self.schema_only => {
                for mut arg in args {
                    arg.bind(&[], &[])?;
                    let ty = arg.ty(&[]);
                    if ty.common(Type::BigInt) != Type::BigInt {
                        return Err("expected integer range bound".into());
                    }
                }
                Cow::Owned(Table::range(kind, vec![]))
            }
            Relation::Range(kind, args, spare) => {
                Cow::Owned(range(kind, args, &self.threads, spare)?)
            }
        };
        if source.columns.len() > table.data.names.len() {
            return Err("too many column aliases".into());
        }
        if !self.schema_only && table.data.rows.len() > MAX_PRODUCT_ROWS {
            return Err("cross product limit".into());
        }
        let names: Vec<_> = table
            .data
            .names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                super::Binding::new(
                    qualifier.clone(),
                    source.columns.get(i).unwrap_or(name).clone(),
                    i,
                )
            })
            .collect();
        self.bind_filter(catalog, filter, deferred, &names, &table.types)?;
        if self.schema_only {
            return Ok(Input {
                branch_ends,
                names,
                columns: table.types.clone(),
                rows: Cow::Owned(vec![]),
            });
        }
        // Only a single source can apply WHERE before joins. For integer
        // equality the comparison cannot fail, so copy just the matching rows.
        let (columns, rows) = match table {
            Cow::Owned(table) => (table.types, Cow::Owned(table.data.rows)),
            Cow::Borrowed(table) => {
                let data = table.data.rows.as_slice();
                let mut rows = Cow::Borrowed(data);
                if let Some((slot, key)) = filter.as_ref().and_then(Expr::integer_equality)
                    && table.types[slot].integer()
                {
                    // A fully matching column can still use borrowed reductions.
                    if data
                        .iter()
                        .all(|row| row[slot].integer() == Some(i128::from(key)))
                    {
                        *filter = None;
                    } else if table.types[slot] == Type::Int {
                        *filter = None;
                        rows = Cow::Owned(
                            data.iter()
                                .filter(|row| row[slot] == Value::Int(key))
                                .cloned()
                                .collect(),
                        );
                    }
                }
                (table.types.clone(), rows)
            }
        };
        Ok(Input {
            branch_ends,
            names,
            columns,
            rows,
        })
    }
    fn scan_sources(&self, sources: Vec<FromItem>, catalog: &Catalog) -> Result<Input<'_>> {
        let mut input: Option<Input<'_>> = None;
        for source in sources {
            let mut chain =
                self.scan(catalog, source.first, &mut None, Destination::Read, vec![])?;
            for (kind, right, condition) in source.joins {
                chain.join(
                    kind,
                    self.scan(catalog, right, &mut None, Destination::Read, vec![])?,
                    condition,
                )?;
            }
            if let Some(left) = &mut input {
                left.join(Join::Cross, chain, Condition::Cross)?;
            } else {
                input = Some(chain);
            }
        }
        Ok(input.unwrap_or_else(|| Input {
            branch_ends: vec![],
            names: vec![],
            columns: vec![],
            rows: Cow::Owned(vec![vec![]]),
        }))
    }
    fn select(
        &self,
        items: Vec<Item>,
        mut sources: Vec<FromItem>,
        mut filter: Option<Expr>,
        group: Option<Expr>,
        mut qualify: Option<Box<Qualify>>,
        SelectProjection {
            catalog,
            mode: projection,
            sequence_page,
            mut runtime_end,
            sort_exprs,
            deferred,
            order,
            hidden_group,
        }: SelectProjection,
    ) -> Result<Table> {
        let mut types = vec![];
        for item in &items {
            if let Item::QualifiedStar(table) = item {
                let mut matches = sources
                    .iter()
                    .flat_map(|chain| {
                        std::iter::once(&chain.first).chain(
                            chain
                                .joins
                                .iter()
                                .filter(|(kind, _, _)| !matches!(kind, Join::Semi | Join::Anti))
                                .map(|(_, source, _)| source),
                        )
                    })
                    .filter(|source| source.qualifier() == Some(table));
                if matches.nth(1).is_some() {
                    return Err(format!("ambiguous table {table}"));
                }
            }
        }
        let mut deferred_source = None;
        let single = sources.len() == 1 && sources[0].joins.is_empty();
        let Input {
            mut branch_ends,
            names,
            columns,
            mut rows,
        } = if single {
            // A single derived source can discard values when the outer
            // EXISTS needs only its row count, not any input columns.
            let mut source = sources.pop().unwrap().first;
            let top_rank = filter.is_none()
                && group.is_none()
                && qualify
                    .as_ref()
                    .is_some_and(|q| q.only_first_rank(&items, &source));
            let destination = if matches!(
                projection,
                Projection::Exists {
                    order: [],
                    distinct: false
                }
            ) && filter
                .as_ref()
                .is_none_or(|x| x.constant_filter().is_some())
                && group.is_none()
                && qualify.is_none()
                && !items.iter().any(|item| matches!(item, Item::Window(..)))
                || top_rank
            {
                Destination::exists()
            } else {
                Destination::Read
            };
            if !self.schema_only
                && !top_rank
                && qualify.is_some()
                && source.sequence_projection().is_some()
            {
                let mut scope = self.clone();
                scope.schema_only = true;
                let input = scope
                    .scan(
                        catalog,
                        source.clone(),
                        &mut None,
                        Destination::Read,
                        vec![],
                    )?
                    .into_owned();
                self.bind_filter(catalog, &mut filter, deferred, &input.names, &input.columns)?;
                deferred_source = Some(source);
                input
            } else {
                self.scan(catalog, source, &mut filter, destination, deferred)?
            }
        } else {
            let input = self.scan_sources(sources, catalog)?;
            self.bind_filter(catalog, &mut filter, deferred, &input.names, &input.columns)?;
            input
        };
        let group = if let Some(mut key) = group {
            key.bind(&names, &columns)?;
            let Expr::Slot(slot) = key else {
                return Err("expected GROUP BY column".into());
            };
            Some(slot)
        } else {
            None
        };
        let mut out = Output::default();
        let mut exprs = vec![];
        let mut aggregates = vec![];
        let mut windows = vec![];
        let mut aliases = vec![];
        for item in items {
            if (qualify.is_some() || !sort_exprs.is_empty())
                && let Item::Window(_, Some(alias)) | Item::Expression(_, Some(alias)) = &item
            {
                aliases.push(SelectAlias {
                    slot: exprs.len(),
                    name: alias.to_ascii_lowercase(),
                    used: false,
                    volatile: matches!(&item, Item::Expression(x, _) if x.is_volatile()),
                });
            }
            match item {
                Item::Window(mut window, alias) => {
                    for key in &mut window.keys {
                        key.column.bind(&names, &columns)?;
                    }
                    out.names
                        .push(alias.unwrap_or_else(|| format!("expr{}", exprs.len())));
                    types.push(window.ty());
                    windows.push((exprs.len(), window));
                    exprs.push(Expr::Literal(Value::Null));
                }
                Item::Aggregate(mut agg, alias) => {
                    out.names.push(
                        alias
                            .map(|a| a.to_ascii_lowercase())
                            .unwrap_or_else(|| format!("expr{}", exprs.len())),
                    );
                    let bind_input = |expr: &mut Expr| {
                        expr.bind_scope(&names, &mut [], 0, columns.len(), &columns)
                    };
                    bind_input(&mut agg.arg)?;
                    if let Some(predicate) = &mut agg.filter {
                        bind_input(predicate)?;
                    }
                    if let AggregateKind::Reduce(Reduction::Positional(position)) = &mut agg.kind {
                        if let Some(predicate) = &mut position.filter {
                            bind_input(predicate)?;
                        }
                        for key in &mut position.keys {
                            let (expr, ty) = &mut key.column;
                            bind_input(expr)?;
                            *ty = expr.ty(&columns);
                            if *ty == Type::Mixed {
                                return Err("invalid aggregate order key type".into());
                            }
                        }
                    }
                    if let AggregateKind::Reduce(Reduction::ArgExtreme { key, .. }) = &mut agg.kind
                    {
                        bind_input(key)?;
                    }
                    if let AggregateKind::Reduce(Reduction::WeightedAvg {
                        weight,
                        denominator,
                        ..
                    }) = &mut agg.kind
                    {
                        bind_input(weight)?;
                        reduction::check_numeric(weight.ty(&columns))?;
                        if let Some(args) = denominator {
                            bind_input(&mut args.0)?;
                            bind_input(&mut args.1)?;
                        }
                    }
                    types.push(agg.bind_type(agg.arg.ty(&columns))?);
                    exprs.push(Expr::Literal(if matches!(agg.kind, AggregateKind::Count) {
                        Value::BigInt(0)
                    } else {
                        Value::Null
                    }));
                    // Extrema are duplicate-insensitive, so don't retain their inputs.
                    let seen = (agg.distinct
                        && !matches!(agg.kind, AggregateKind::Min | AggregateKind::Max))
                    .then(|| (Distinct::default(), agg.arg.ty(&columns)));
                    aggregates.push((exprs.len() - 1, agg, seen));
                }
                Item::Star | Item::QualifiedStar(_) => {
                    let qualifier = if let Item::QualifiedStar(table) = item {
                        Some(table)
                    } else {
                        None
                    };
                    let start = exprs.len();
                    for binding in &names {
                        if let Some(i) = binding.resolve(&qualifier) {
                            out.names.push(binding.name.clone());
                            exprs.push(Expr::Slot(i));
                            types.push(columns[i]);
                        }
                    }
                    if exprs.len() == start {
                        return Err("star requires a source".into());
                    }
                }
                Item::Expression(mut x, alias) => {
                    out.names
                        .push(
                            alias
                                .map(|a| a.to_ascii_lowercase())
                                .unwrap_or_else(|| match &x {
                                    Expr::Column(_, n) => n.clone(),
                                    _ => format!("expr{}", exprs.len()),
                                }),
                        );
                    x.bind_scope(&names, &mut [], 0, columns.len(), &columns)?;
                    types.push(x.ty(&columns));
                    exprs.push(x);
                }
            }
        }
        // Output names take precedence. Keep a single extra slot outside the visible schema.
        if let Some(slot) = group
            && sort_exprs.is_empty()
        {
            for key in order {
                if let SortColumn::Name(name) = &key.column
                    && !out.names.contains(name)
                {
                    let mut input = Expr::Column(None, name.clone());
                    input.bind_scope(&names, &mut [], 0, columns.len(), &columns)?;
                    if !matches!(input, Expr::Slot(i) if i == slot) {
                        return Err("ungrouped column in ORDER BY".into());
                    }
                    if hidden_group.is_none() {
                        *hidden_group = Some(name.clone());
                        sort_exprs.push(Expr::Slot(slot));
                        types.push(columns[slot]);
                    }
                }
            }
        }
        // Resolve ordinals against the expanded visible width, before volatile projections run.
        for key in order {
            key.resolve(std::slice::from_ref(&out.names), hidden_group.as_deref())?;
        }
        // Inside an expression, input names take precedence over SELECT aliases.
        // Visible names take precedence over hidden group keys.
        if !sort_exprs.is_empty() && hidden_group.is_none() {
            let restricted = group.is_some()
                || !aggregates.is_empty()
                || !windows.is_empty()
                || qualify.is_some();
            let scope = [columns.as_slice(), &types].concat();
            for expr in sort_exprs.iter_mut() {
                // A wildcard can hide the matching projection's ordinal until binding.
                let projected = if !restricted && matches!(expr, Expr::Random(_)) {
                    exprs.iter().rposition(|x| matches!(x, Expr::Random(_)))
                } else {
                    expr.nextval_key()
                        .and_then(|key| exprs.iter().rposition(|x| x.nextval_key() == Some(key)))
                };
                if let Some(slot) = projected {
                    *expr = Expr::Slot(columns.len() + slot);
                } else if restricted {
                    return Err(
                        "ORDER BY expressions require an ungrouped, non-windowed SELECT".into(),
                    );
                } else {
                    expr.bind_scope(&names, &mut aliases, 0, columns.len(), &scope)?;
                }
                types.push(expr.ty(&scope));
            }
        }
        let needs_aliases = aliases.iter().any(|alias| alias.used);
        // QUALIFY still evaluates referenced aliases itself. Only the final
        // projection can omit values, and ORDER BY must keep its keys.
        let (prior_rows, required) = match projection {
            Projection::All { prior_rows } => (prior_rows, None),
            Projection::Exists { order, distinct } => {
                let mut keep = vec![false; types.len()];
                if distinct {
                    keep[..exprs.len()].fill(true);
                }
                for key in order {
                    for slot in
                        key.resolve(std::slice::from_ref(&out.names), hidden_group.as_deref())?
                    {
                        keep[slot] = true;
                    }
                }
                if keep[exprs.len()..].contains(&true) {
                    for alias in aliases.iter().filter(|a| a.used) {
                        keep[alias.slot] = true;
                    }
                    for expr in sort_exprs.iter() {
                        if let Expr::Slot(i) = expr
                            && *i >= columns.len()
                        {
                            keep[*i - columns.len()] = true;
                        }
                    }
                }
                (0, Some(keep))
            }
        };
        let new_output = || -> Result<super::Row> {
            let mut values = Vec::new();
            values
                .try_reserve_exact(exprs.len() + sort_exprs.len())
                .map_err(|_| "not enough memory for projection")?;
            Ok(values)
        };
        let project_column =
            |i: usize, expr: &Expr, row: &[Value], values: &mut super::Row| -> Result<()> {
                let value = if required.as_ref().is_some_and(|keep| !keep[i]) {
                    Value::Null
                } else if i < exprs.len() {
                    expr.eval(row)?
                } else if let Expr::Slot(slot) = expr
                    && *slot >= columns.len()
                {
                    values[*slot - columns.len()].clone()
                } else if needs_aliases {
                    expr.eval(&[row, &values[..exprs.len()]].concat())?
                } else {
                    expr.eval(row)?
                };
                values.push(value);
                Ok(())
            };
        let project = |row: &[Value]| -> Result<super::Row> {
            let mut values = new_output()?;
            if required.is_none() && sort_exprs.is_empty() {
                for expr in &exprs {
                    values.push(expr.eval(row)?);
                }
                return Ok(values);
            }
            for (i, expr) in exprs.iter().chain(sort_exprs.iter()).enumerate() {
                project_column(i, expr, row, &mut values)?;
            }
            Ok(values)
        };
        let hidden = qualify.as_ref().map_or(0, |q| q.windows.len());
        if let Some(q) = &mut qualify {
            if windows.is_empty() && q.windows.is_empty() {
                return Err("QUALIFY requires a window function".into());
            }
            q.bind(&names, &mut aliases, &columns, &types)?;
            for (i, window) in q.windows.drain(..).enumerate() {
                windows.push((exprs.len() + i, window));
            }
        }
        if !windows.is_empty() && (group.is_some() || !aggregates.is_empty()) {
            return Err("ranking over grouped results requires a derived table".into());
        }
        if let Some(slot) = group
            && columns[slot] == Type::Mixed
        {
            return Err("unsupported mixed GROUP BY types".into());
        }
        if (group.is_some() || !aggregates.is_empty())
            && !exprs
                .iter()
                .all(|x| x.depends_only_on(crate::Dependency::Group(group)))
        {
            return Err("ungrouped column in projection".into());
        }
        if self.schema_only {
            return Ok(Table { types, data: out });
        }
        if let Some(mut source) = deferred_source {
            // Outer expressions, WHERE, windows and QUALIFY have now bound.
            // Keep slot positions intact without executing discarded calls.
            if let Some(items) = source.sequence_projection() {
                for (item, name) in items.iter_mut().zip(&names) {
                    if !name.referenced.get()
                        && let Item::Expression(expr, _) = item
                        && expr.has_sequence()
                        // A subquery IN probe participates in the membership join.
                        && !matches!(expr, Expr::In(predicate) if predicate.has_query())
                    {
                        *expr = Expr::Literal(Value::Null);
                    }
                }
            }
            let input = self.scan(catalog, source, &mut None, Destination::Read, vec![])?;
            rows = input.rows;
            branch_ends = input.branch_ends;
        }
        let global = group.is_none() && !aggregates.is_empty();
        if let Some(keep) = &required {
            aggregates.retain(|(slot, _, _)| keep[*slot]);
        }
        // Pruned aggregate inputs must not consume seeded streams.
        for (_, agg, _) in &aggregates {
            agg.arg.initialize_random();
            if let Some(predicate) = &agg.filter {
                predicate.initialize_random();
            }
            match &agg.kind {
                AggregateKind::Reduce(Reduction::Positional(position)) => {
                    if let Some(predicate) = &position.filter {
                        predicate.initialize_random();
                    }
                    for key in &position.keys {
                        key.column.0.initialize_random();
                    }
                }
                AggregateKind::Reduce(Reduction::ArgExtreme { key, .. }) => key.initialize_random(),
                AggregateKind::Reduce(Reduction::WeightedAvg {
                    weight,
                    denominator,
                    ..
                }) => {
                    weight.initialize_random();
                    if let Some(args) = denominator {
                        args.0.initialize_random();
                        args.1.initialize_random();
                    }
                }
                _ => {}
            }
        }
        // Reserve projection streams only after the SELECT and QUALIFY have bound.
        for (i, expr) in exprs.iter().chain(sort_exprs.iter()).enumerate() {
            if required.as_ref().is_none_or(|keep| keep[i]) {
                expr.initialize_random();
            }
        }
        if global {
            out.rows.push(project(&[])?);
            // Preserve the global aggregate row even with no live arguments.
            if aggregates.is_empty() {
                for row in rows.iter() {
                    if let Some(x) = &filter {
                        x.matches_filter(row, true)?;
                    }
                }
                return Ok(Table { types, data: out });
            }
        }
        // Reject a known oversized UNION before widening its next branch.
        if filter.is_none() && group.is_none() && aggregates.is_empty() && qualify.is_none() {
            check_union_size(prior_rows, rows.len())?;
        }
        const VECTOR_SIZE: usize = 2048;
        let sequences = exprs
            .iter()
            .chain(sort_exprs.iter())
            .any(Expr::has_sequence);
        let branches = || {
            branch_ends
                .iter()
                .copied()
                .chain([rows.len()])
                .scan(0, |start, end| {
                    let branch = &rows[*start..end];
                    *start = end;
                    Some(branch)
                })
        };
        // DuckDB pushes small constant limits below a volatile projection only without offset.
        let pushed = sequence_page.and_then(|(n, offset)| (n < 8192 && offset == 0).then_some(n));
        let mut page_end = || match &mut runtime_end {
            Some(resolve) => resolve(),
            None => Ok(sequence_page.map_or(usize::MAX, |(n, offset)| n.saturating_add(offset))),
        };
        // A projected expression consumes its entire vector before the next expression runs.
        let project_vector = |input: &[&super::Row], output: &mut Vec<super::Row>| -> Result<()> {
            let start = output.len();
            for _ in input {
                output.push(new_output()?);
            }
            for (i, expr) in exprs.iter().chain(sort_exprs.iter()).enumerate() {
                for (row, values) in input.iter().zip(&mut output[start..]) {
                    project_column(i, expr, row, values)?;
                }
            }
            Ok(())
        };
        if !windows.is_empty() {
            // A single global sort determines the input order for QUALIFY and projection.
            let ordered = matches!(windows.as_slice(), [(_, w)] if w.globally_ordered());
            let deferred_projection = sequences || (ordered && exprs.iter().any(Expr::is_volatile));
            // A potentially oversized UNION branch must finish filtering before projection.
            // Keep WHERE and QUALIFY together on each streaming vector.
            let unordered = sequences && windows.iter().all(|(_, window)| window.keys.is_empty());
            let mut remaining = rows.len();
            let ranks: Vec<_> = windows
                .iter()
                .map(|(i, _)| *i)
                .filter(|i| *i < exprs.len())
                .collect();
            let mut ranked = 0;
            let batches = branches()
                .flat_map(|branch| branch.chunks(VECTOR_SIZE))
                .take_while(|_| unordered)
                .chain((!unordered).then_some(rows.as_ref()));
            let mut pending = Vec::new();
            let mut survivors = 0;
            for batch in batches {
                let buffer =
                    unordered && check_union_size(prior_rows, survivors + remaining).is_err();
                remaining -= batch.len();
                let mut selected = Vec::new();
                let mut ends = Vec::new();
                for row in batch {
                    if let Some(x) = &filter
                        && !x.matches_filter(row, true)?
                    {
                        continue;
                    }
                    selected.push(row);
                }
                let mut values = Vec::new();
                if qualify.is_some() || deferred_projection {
                    values.resize_with(selected.len(), || vec![Value::Null; exprs.len() + hidden]);
                } else {
                    check_union_size(prior_rows, selected.len())?;
                    for row in &selected {
                        values.push(project(row)?);
                    }
                }
                for (slot, window) in &windows {
                    window.apply(&mut selected, &mut values, *slot, &columns, ranked, ordered)?;
                }
                ranked += selected.len();
                if deferred_projection && !buffer {
                    ends.extend(
                        (0..selected.len())
                            .step_by(VECTOR_SIZE)
                            .map(|start| (start + VECTOR_SIZE).min(selected.len())),
                    );
                }
                if let Some(q) = &qualify {
                    q.filter(
                        &mut selected,
                        &mut values,
                        &exprs,
                        &ranks,
                        (!deferred_projection).then_some(project),
                        &mut ends,
                    )?;
                }
                survivors += values.len();
                check_union_size(prior_rows, survivors)?;
                if buffer {
                    if !selected.is_empty() {
                        let mut kept = Vec::with_capacity(selected.len() * ranks.len());
                        for row in values {
                            kept.extend(ranks.iter().map(|&slot| row[slot].clone()));
                        }
                        pending.push((selected, kept));
                    }
                    if check_union_size(prior_rows, survivors + remaining).is_ok() {
                        for (input, kept) in pending.drain(..) {
                            let start = out.rows.len();
                            project_vector(&input, &mut out.rows)?;
                            for (row, saved) in out.rows[start..]
                                .iter_mut()
                                .zip(kept.chunks(ranks.len().max(1)))
                            {
                                for (&slot, rank) in ranks.iter().zip(saved) {
                                    row[slot] = rank.clone();
                                }
                            }
                        }
                    }
                    continue;
                }
                if !deferred_projection {
                    out.rows = values;
                    break;
                }
                let mut start = 0;
                for end in ends {
                    if start == end {
                        continue;
                    }
                    let produced = out.rows.len();
                    let count = pushed.map_or(end - start, |n| {
                        (end - start).min(n.saturating_sub(produced))
                    });
                    project_vector(&selected[start..start + count], &mut out.rows)?;
                    for (row, ranks_row) in out.rows[produced..].iter_mut().zip(&values[start..end])
                    {
                        for &slot in &ranks {
                            row[slot] = ranks_row[slot].clone();
                        }
                    }
                    start = end;
                    if sequences && out.rows.len() >= page_end()? {
                        return Ok(Table { types, data: out });
                    }
                }
            }
            return Ok(Table { types, data: out });
        }
        // Identity projections can reuse the scan, unless grouping must widen the key.
        if filter.is_none()
            && sort_exprs.is_empty()
            && exprs.len() == columns.len()
            && exprs
                .iter()
                .enumerate()
                .all(|(i, expr)| matches!(expr, Expr::Slot(j) if *j == i))
            && group.is_none_or(|slot| columns[slot] != Type::Double)
        {
            out.rows = if let Some(slot) = group {
                group_identity(rows, slot, columns[slot])?
            } else {
                match rows {
                    Cow::Owned(rows) => rows,
                    // Drop the partial copy before allocating the diagnostic.
                    Cow::Borrowed(rows) => {
                        copy_scan(rows).map_err(|_| "not enough memory for scan")?
                    }
                }
            };
            return Ok(Table { types, data: out });
        }
        if group.is_none() && aggregates.is_empty() {
            if sequences {
                let mut selected = Vec::with_capacity(rows.len().min(VECTOR_SIZE));
                for branch in branches() {
                    if pushed.is_some_and(|n| out.rows.len() >= n) {
                        break;
                    }
                    for vector in branch.chunks(VECTOR_SIZE) {
                        selected.clear();
                        for row in vector {
                            if let Some(x) = &filter
                                && !x.matches_filter(row, true)?
                            {
                                continue;
                            }
                            selected.push(row);
                        }
                        let start = out.rows.len();
                        if let Some(n) = pushed {
                            selected.truncate(n.saturating_sub(start));
                        }
                        project_vector(&selected, &mut out.rows)?;
                        if !selected.is_empty() && out.rows.len() >= page_end()? {
                            break;
                        }
                    }
                }
                return Ok(Table { types, data: out });
            }
            out.rows = rows.into_owned();
            let project_rows = |_: usize, chunk: &mut [super::Row]| -> Result<()> {
                for row in chunk {
                    if let Some(x) = &filter
                        && !x.matches_filter(row, true)?
                    {
                        // A projection always has at least one column.
                        *row = Vec::new();
                    } else if required.is_none()
                        && sort_exprs.is_empty()
                        && row.len() == 1
                        && let [expr] = exprs.as_slice()
                    {
                        row[0] = expr.eval(row)?;
                    } else {
                        *row = project(row)?;
                    }
                }
                Ok(())
            };
            if let Some(resolve_end) = runtime_end {
                // DuckDB's streaming limit sees the first nonempty vector
                // after projection, then stops requesting vectors at the page end.
                let mut produced = 0;
                let mut scanned = 0;

                for chunk in out.rows.chunks_mut(VECTOR_SIZE) {
                    project_rows(0, chunk)?;
                    scanned += chunk.len();
                    produced += chunk.iter().filter(|row| !row.is_empty()).count();
                    if produced > 0 && produced >= resolve_end()? {
                        break;
                    }
                }
                out.rows.truncate(scanned);
            } else if filter.as_ref().is_some_and(Expr::has_sequence) {
                project_rows(0, &mut out.rows)?;
            } else {
                self.threads.for_rows(&mut out.rows, project_rows)?;
            }
            if filter.is_some() {
                out.rows.retain(|row| !row.is_empty());
            }
            return Ok(Table { types, data: out });
        }
        if group.is_none()
            && filter.is_none()
            && aggregates.len() == exprs.len()
            && let Some(values) = aggregates
                .iter()
                .map(|(_, agg, _)| agg.reduce(&rows, &columns))
                .collect::<Option<_>>()
        {
            out.rows[0] = values;
            return Ok(Table { types, data: out });
        }
        let mut groups = HashMap::new();
        let mut visit = |row: &super::Row| -> Result<()> {
            if let Some(x) = &filter
                && !x.matches_filter(row, true)?
            {
                return Ok(());
            }
            let index = if let Some(slot) = group {
                match groups.entry(GroupKey::new(&row[slot])) {
                    Entry::Occupied(e) => *e.get(),
                    Entry::Vacant(e) => {
                        // Widen only the projected key, not filter or aggregate inputs.
                        if columns[slot] == Type::Double
                            && !matches!(row[slot], Value::Real(_) | Value::Null)
                        {
                            let mut widened = row.clone();
                            widened[slot] = row[slot].clone().cast(Type::Double)?;
                            out.rows.push(project(&widened)?);
                        } else {
                            out.rows.push(project(row)?);
                        }
                        *e.insert(out.rows.len() - 1)
                    }
                }
            } else {
                0
            };
            for (i, agg, seen) in &mut aggregates {
                let mut value = agg.arg.eval(row)?;
                if let Some(predicate) = &agg.filter
                    && !predicate.matches_filter(row, true)?
                {
                    // Both arguments must still be evaluated on excluded rows.
                    if let AggregateKind::Reduce(Reduction::ArgExtreme { key, .. }) = &agg.kind {
                        key.eval(row)?;
                    }
                    continue;
                }
                if value == Value::Null && !matches!(agg.kind, AggregateKind::Reduce(_)) {
                    continue;
                }
                if let Some((seen, input)) = seen {
                    if *input == Type::Double {
                        value = value.cast(Type::Double)?;
                    }
                    if !seen.insert(index, &value)? {
                        continue;
                    }
                }
                agg.update(&mut out.rows[index][*i], value, types[*i], row, index)?;
            }
            Ok(())
        };
        match rows {
            Cow::Borrowed(rows) => rows.iter().try_for_each(visit)?,
            Cow::Owned(rows) => rows.into_iter().try_for_each(|row| visit(&row))?,
        }
        for (i, agg, _) in aggregates {
            if let AggregateKind::Reduce(Reduction::StddevSamp(samples)) = &agg.kind {
                for (row, sample) in out.rows.iter_mut().zip(samples) {
                    row[i] = sample.stddev();
                }
                continue;
            }
            if let AggregateKind::Reduce(Reduction::WeightedAvg { totals, .. }) = &agg.kind {
                // Built-in macros always use floating division, even under integer_division.
                for (row, total) in out.rows.iter_mut().zip(totals) {
                    row[i] = row[i].binary(&Token::Div, total)?;
                }
                continue;
            }
            if let AggregateKind::Reduce(Reduction::Avg { counts, .. }) = &agg.kind {
                for (group, row) in out.rows.iter_mut().enumerate() {
                    row[i] = match row[i] {
                        Value::Null => continue,
                        Value::HugeInt(sum) => {
                            Value::Real(reduction::integer_average(sum, counts[group]))
                        }
                        Value::Real(sum) => Value::Real(sum / counts[group] as f64),
                        _ => unreachable!(),
                    };
                }
                continue;
            }
            if types[i] == Type::Double
                && (group.is_some()
                    || agg.distinct
                    || matches!(agg.kind, AggregateKind::Max | AggregateKind::Reduce(_)))
            {
                for row in &mut out.rows {
                    row[i] = row[i].clone().cast(Type::Double)?;
                }
            }
        }
        Ok(Table { types, data: out })
    }
}

fn check_union_size(prior: usize, additional: usize) -> Result<()> {
    if prior.saturating_add(additional) > MAX_PRODUCT_ROWS {
        return Err("UNION ALL row limit".into());
    }
    Ok(())
}

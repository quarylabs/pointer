mod constraint;
mod inspect;
mod mutation;
mod window;
use super::{Catalog, Expr, Output, Parser, Result, Token, Type, Value};
use mutation::Mutation;
pub(super) use mutation::StoredTable;
use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::sync::Arc;
use window::Window;

#[derive(Hash, PartialEq, Eq)]
enum GroupKey {
    Null,
    Bool(bool),
    Text(Box<str>),
    TextList(Box<[Option<String>]>),
    Number(u64),
}

impl GroupKey {
    fn new(value: &Value) -> Self {
        let n = match value {
            Value::Null => return Self::Null,
            Value::Bool(b) => return Self::Bool(*b),
            Value::Text(s) => return Self::Text(s.as_str().into()),
            Value::TextList(v) => return Self::TextList(v.as_slice().into()),
            Value::Int(n) => f64::from(*n),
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

const MAX_PRODUCT_ROWS: usize = 1_000_000;

#[derive(Clone, Default)]
pub(super) struct Table {
    types: Vec<Type>,
    data: Output,
}

pub(super) enum Statement {
    Threads(Option<Expr>),
    Create(
        String,
        Vec<String>,
        Vec<Type>,
        Vec<Option<Expr>>,
        Vec<constraint::Definition>,
    ),
    CreateAs(String, Query),
    Insert(String, Option<Vec<String>>, Query, bool),
    Mutate(String, Mutation),
    Read(Query),
}
#[derive(Default)]
pub(super) struct Query {
    terms: Vec<Term>,
    order: Vec<SortKey>,
    limit: Option<usize>,
}
struct SortKey<C = SortColumn> {
    column: C,
    descending: bool,
    nulls_first: bool,
}
enum SortColumn {
    All,
    Name(String),
    Position(usize),
}

impl SortKey {
    fn resolve(&self, branches: &[Vec<String>]) -> Result<std::ops::Range<usize>> {
        let index = match &self.column {
            SortColumn::All => return Ok(0..branches[0].len()),
            SortColumn::Position(n) if (1..=branches[0].len()).contains(n) => n - 1,
            SortColumn::Position(_) => return Err("ORDER BY position out of range".into()),
            SortColumn::Name(name) => {
                let mut slot = None;
                for names in branches {
                    for (i, n) in names.iter().enumerate() {
                        if n == name && slot.replace(i).is_some_and(|old| old != i) {
                            return Err(format!("ambiguous ORDER BY column {name}"));
                        }
                    }
                }
                slot.ok_or_else(|| format!("unknown ORDER BY column {name}"))?
            }
        };
        Ok(index..index + 1)
    }
}
impl<C> SortKey<C> {
    fn compare(&self, a: &Value, b: &Value) -> std::cmp::Ordering {
        let (a_null, b_null) = (a == &Value::Null, b == &Value::Null);
        if a_null || b_null {
            return if self.nulls_first {
                b_null.cmp(&a_null)
            } else {
                a_null.cmp(&b_null)
            };
        }
        let order = a.compare(b).expect("validated sort column");
        if self.descending {
            order.reverse()
        } else {
            order
        }
    }
}
pub(super) enum Term {
    ShowTables,
    Describe(String),
    Values(Vec<Vec<Expr>>),
    Select {
        items: Vec<Item>,
        sources: Vec<FromItem>,
        filter: Option<Expr>,
        group: Option<Expr>,
    },
}
pub(super) enum Item {
    Window(Window, Option<String>),
    Star,
    Expression(Expr, Option<String>),
    Aggregate(Aggregate, Option<String>),
}
#[derive(Clone, Copy, PartialEq)]
enum AggregateKind {
    Count,
    Min,
    Max,
    Sum,
    Product,
}

pub(super) struct Aggregate {
    kind: AggregateKind,
    arg: Expr,
    distinct: bool,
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
    fn result_type(&self, input: Type) -> Result<Type> {
        use AggregateKind::*;
        if self.distinct && input == Type::Mixed {
            return Err("unsupported mixed DISTINCT types".into());
        }
        match self.kind {
            Count => Ok(Type::Int),
            Min | Max => Ok(input),
            Sum | Product => match input {
                Type::Int | Type::Null if self.kind == Sum => Ok(Type::Int),
                Type::Int | Type::Null | Type::Float | Type::Double => Ok(Type::Double),
                _ => Err("expected number in SUM or PRODUCT".into()),
            },
        }
    }

    fn update(&self, state: &mut Value, value: Value, result_type: Type) -> Result<()> {
        use AggregateKind::*;
        match self.kind {
            Count => *state = state.clone().binary(&Token::Plus, Value::Int(1))?,
            Sum | Product => {
                let value = value.cast(result_type)?;
                *state = if *state == Value::Null {
                    value
                } else {
                    let op = if self.kind == Sum {
                        Token::Plus
                    } else {
                        Token::Mul
                    };
                    state.clone().binary(&op, value)?
                };
            }
            Min | Max => {
                let better = if self.kind == Min {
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

pub(super) struct FromItem {
    first: Source,
    joins: Vec<(Join, Source, Option<Expr>)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Join {
    Cross,
    AsofInner,
    AsofLeft,
    Inner,
    Left,
    Right,
    Full,
    Semi,
    Anti,
}

struct AsofKey<'a> {
    left: &'a Expr,
    right: &'a Expr,
    op: Token,
    prefer: std::cmp::Ordering,
    before: Vec<&'a Expr>,
    after: Vec<&'a Expr>,
}

impl<'a> AsofKey<'a> {
    fn bind(predicate: &'a Expr, width: usize) -> Result<Self> {
        fn flatten<'a>(expr: &'a Expr, terms: &mut Vec<&'a Expr>) {
            if let Expr::And(l, r) = expr {
                flatten(l, terms);
                flatten(r, terms);
            } else {
                terms.push(expr);
            }
        }
        let mut terms = vec![];
        flatten(predicate, &mut terms);
        let mut key = None;
        for (i, &term) in terms.iter().enumerate() {
            if let Some(parts) = Self::ordering(term, width) {
                if key.is_some() {
                    return Err("multiple ASOF inequalities".into());
                }
                key = Some((i, parts));
            }
        }
        let (i, (left, op, right)) = key.ok_or("missing ASOF inequality")?;
        let after = terms.split_off(i + 1);
        terms.pop();
        let prefer = if matches!(op, Token::Gt | Token::GtEq) {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Less
        };
        Ok(Self {
            left,
            right,
            op,
            prefer,
            before: terms,
            after,
        })
    }

    fn ordering(expr: &'a Expr, width: usize) -> Option<(&'a Expr, Token, &'a Expr)> {
        let Expr::Binary(l, op, r) = expr else {
            return None;
        };
        let reversed = match op {
            Token::Gt => Token::Lt,
            Token::GtEq => Token::LtEq,
            Token::Lt => Token::Gt,
            Token::LtEq => Token::GtEq,
            _ => return None,
        };
        // Track both inputs in one pass; a constant alone cannot order matches.
        fn sides(expr: &Expr, width: usize) -> (bool, bool) {
            match expr {
                Expr::Slot(i) => (*i < width, *i >= width),
                Expr::IsNull(x, _) | Expr::Neg(x) | Expr::Abs(x) | Expr::Cast(x, _) => {
                    sides(x, width)
                }
                Expr::Binary(l, _, r) | Expr::And(l, r) => {
                    let (ll, lr) = sides(l, width);
                    let (rl, rr) = sides(r, width);
                    (ll || rl, lr || rr)
                }
                Expr::Column(..) => unreachable!("unbound ASOF expression"),
                _ => (false, false),
            }
        }
        match (sides(l, width), sides(r, width)) {
            ((true, false), (false, true)) => Some((l, op.clone(), r)),
            ((false, true), (true, false)) => Some((r, reversed, l)),
            _ => None,
        }
    }

    fn matches(terms: &[&Expr], row: &[Value]) -> Result<bool> {
        for term in terms {
            if !term.matches_filter(row)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn nearest<'r>(
        &self,
        left: &mut super::Row,
        right: &'r [super::Row],
        keys: &mut [Option<Value>],
    ) -> Result<Option<&'r super::Row>> {
        fn cached<'a>(
            slot: &'a mut Option<Value>,
            expr: &Expr,
            row: &[Value],
        ) -> Result<&'a Value> {
            Ok(match slot {
                Some(value) => value,
                None => slot.insert(expr.eval(row)?),
            })
        }

        let width = left.len();
        let mut probe = None;
        let mut best: Option<(&Value, &super::Row)> = None;
        for (row, slot) in right.iter().zip(keys) {
            left.extend_from_slice(row);
            // Cache by input row, but only once earlier conjuncts have passed.
            if Self::matches(&self.before, left)? {
                let bound = cached(&mut probe, self.left, left)?;
                let candidate = cached(slot, self.right, left)?;
                if bound.clone().binary(&self.op, candidate.clone())? == Value::Bool(true)
                    && Self::matches(&self.after, left)?
                {
                    let better = match best {
                        None => true,
                        Some((current, _)) => candidate.compare(current)? == self.prefer,
                    };
                    if better {
                        best = Some((candidate, row));
                    }
                }
            }
            left.truncate(width);
        }
        Ok(best.map(|(_, row)| row))
    }
}

struct Input {
    names: Vec<(Option<String>, String)>,
    columns: Vec<Type>,
    rows: Vec<super::Row>,
}

impl Input {
    fn join(&mut self, kind: Join, right: Input, mut on: Option<Expr>) -> Result<()> {
        let left_width = self.names.len();
        let right_width = right.names.len();
        self.names.extend(right.names);
        if let Some(expr) = &mut on {
            expr.bind(&self.names)?;
        }
        let existence = matches!(kind, Join::Semi | Join::Anti);
        if existence {
            self.names.truncate(left_width);
        } else {
            self.columns.extend(right.columns);
        }
        if self.rows.len().saturating_mul(right.rows.len()) > MAX_PRODUCT_ROWS {
            return Err("cross product limit".into());
        }
        if matches!(kind, Join::AsofInner | Join::AsofLeft) {
            let predicate = on.as_ref().ok_or("ASOF requires ON")?;
            let key = AsofKey::bind(predicate, left_width)?;
            if self.rows.is_empty() {
                return Ok(());
            }
            let mut keys = vec![None; right.rows.len()];
            let mut rows = vec![];
            for mut left in self.rows.drain(..) {
                if let Some(r) = key.nearest(&mut left, &right.rows, &mut keys)? {
                    left.extend_from_slice(r);
                } else if kind == Join::AsofLeft {
                    left.resize(left_width + right_width, Value::Null);
                } else {
                    continue;
                }
                rows.push(left);
            }
            self.rows = rows;
            return Ok(());
        }
        let mut rows = vec![];
        let mut matched_right = vec![false; right.rows.len()];
        for mut left in self.rows.drain(..) {
            let mut matched = false;
            for (i, r) in right.rows.iter().enumerate() {
                left.extend_from_slice(r);
                let hit = match &on {
                    Some(expr) => expr.matches_filter(&left)?,
                    None => true,
                };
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
            for (matched, r) in matched_right.into_iter().zip(right.rows) {
                if !matched {
                    let mut row = vec![Value::Null; left_width];
                    row.extend(r);
                    rows.push(row);
                }
            }
        }
        if rows.len() > MAX_PRODUCT_ROWS {
            return Err("join result limit".into());
        }
        self.rows = rows;
        Ok(())
    }
}

struct Source {
    relation: Relation,
    alias: Option<String>,
    columns: Vec<String>,
}
impl Source {
    fn qualifier(&self) -> Option<&str> {
        self.alias.as_deref().or(match &self.relation {
            Relation::Table(name) => Some(name),
            Relation::Range(_) => Some("range"),
            Relation::Derived(_) => None,
        })
    }
}
enum Relation {
    Table(String),
    Derived(Query),
    Range(Vec<Expr>),
}

fn range(args: Vec<Expr>, threads: &super::threads::Threads) -> Result<Table> {
    let mut bounds = vec![];
    let mut empty = false;
    for arg in args {
        match arg.eval(&[])? {
            Value::Int(n) => bounds.push(i64::from(n)),
            Value::Null => empty = true,
            _ => return Err("expected integer range bound".into()),
        }
    }
    if empty {
        return Ok(Table::range(vec![]));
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
    let distance = ((end - start) * step.signum()).max(0);
    let len = (distance + step.abs() - 1) / step.abs();
    if len > MAX_PRODUCT_ROWS as i64 {
        return Err("range limit".into());
    }
    let mut rows = vec![vec![]; len as usize];
    threads.for_rows(&mut rows, |offset, chunk| {
        for (i, row) in chunk.iter_mut().enumerate() {
            *row = vec![Value::Int((start + (offset + i) as i64 * step) as i32)];
        }
        Ok(())
    })?;
    Ok(Table::range(rows))
}

impl Table {
    fn range(rows: Vec<super::Row>) -> Self {
        Self {
            types: vec![Type::Int],
            data: Output {
                names: vec!["range".into()],
                rows,
            },
        }
    }

    fn cast_rows(types: &[Type], rows: &mut [super::Row]) -> Result<()> {
        for row in rows {
            for (v, t) in row.iter_mut().zip(types) {
                *v = v.clone().cast(*t)?;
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
            return Ok(None);
        };
        let distinct = self.keyword("distinct");
        let arg = if kind == Count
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
        if self.keyword("set") {
            self.keyword("global");
            super::threads::check_name(&self.ident()?)?;
            if !self.keyword("to") {
                self.expect(Token::Eq)?;
            }
            let value = if self.keyword("default") {
                None
            } else {
                Some(self.expr(0, 0)?)
            };
            Ok(Statement::Threads(value))
        } else if self.keyword("reset") {
            self.keyword("global");
            super::threads::check_name(&self.ident()?)?;
            Ok(Statement::Threads(None))
        } else if self.keyword("pragma") {
            super::threads::check_name(&self.ident()?)?;
            self.expect(Token::Eq)?;
            Ok(Statement::Threads(Some(self.expr(0, 0)?)))
        } else if self.keyword("create") {
            self.require("table")?;
            let name = self.declared_name()?;
            if self.keyword("as") {
                return Ok(Statement::CreateAs(name, self.query(0)?));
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
            Ok(Statement::Create(name, names, types, defaults, constraints))
        } else if self.keyword("insert") {
            self.require("into")?;
            let name = self.ident()?;
            let columns = if self.eat(Token::LParen) {
                let mut list = vec![self.ident()?];
                while self.eat(Token::Comma) {
                    list.push(self.ident()?);
                }
                self.expect(Token::RParen)?;
                Some(list)
            } else {
                None
            };
            let query = self.query(0)?;
            let skip_conflicts = self.keyword("on");
            if skip_conflicts {
                self.require("conflict")?;
                self.require("do")?;
                self.require("nothing")?;
            }
            Ok(Statement::Insert(name, columns, query, skip_conflicts))
        } else if self.keyword("update") {
            let name = self.ident()?;
            let alias = self.alias()?;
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
                },
            ))
        } else if self.keyword("delete") {
            self.require("from")?;
            Ok(Statement::Mutate(
                self.ident()?,
                Mutation::Delete(self.filter()?),
            ))
        } else if self.keyword("alter") {
            self.require("table")?;
            Ok(Statement::Mutate(self.ident()?, self.alter()?))
        } else if self.keyword("drop") {
            self.require("table")?;
            let if_exists = self.keyword("if");
            if if_exists {
                self.require("exists")?;
            }
            Ok(Statement::Mutate(
                self.ident()?,
                Mutation::DropTable { if_exists },
            ))
        } else {
            Ok(Statement::Read(self.query(0)?))
        }
    }
    fn filter(&mut self) -> Result<Option<Expr>> {
        self.keyword("where").then(|| self.expr(0, 0)).transpose()
    }
    fn query(&mut self, depth: u8) -> Result<Query> {
        if depth > 24 {
            return Err("query depth limit".into());
        }
        if self.keyword("show") || self.keyword("describe") || self.keyword("desc") {
            return Ok(Query {
                terms: vec![self.inspection()?],
                ..Query::default()
            });
        }
        let mut terms = vec![];
        loop {
            if self.keyword("values") {
                terms.push(self.values()?)
            } else {
                self.require("select")?;
                let mut items = vec![];
                loop {
                    if self.eat(Token::Mul) {
                        items.push(Item::Star)
                    } else if let Some(agg) = self.aggregate()? {
                        items.push(Item::Aggregate(agg, self.alias()?))
                    } else if let Some(window) = self.ranking_window()? {
                        items.push(Item::Window(window, self.alias()?))
                    } else {
                        items.push(Item::Expression(self.expr(0, 0)?, self.alias()?))
                    }
                    if !self.eat(Token::Comma) {
                        break;
                    }
                }
                let sources = self.parse_from_clause(depth)?;
                let filter = self.filter()?;
                let group = if self.keyword("group") {
                    self.require("by")?;
                    Some(self.expr(0, 0)?)
                } else {
                    None
                };
                terms.push(Term::Select {
                    items,
                    sources,
                    filter,
                    group,
                });
            }
            if !self.keyword("union") {
                break;
            }
            self.require("all")?;
        }
        let mut order = vec![];
        if self.keyword("order") {
            self.require("by")?;
            loop {
                let column = if order.is_empty() && self.keyword("all") {
                    SortColumn::All
                } else if matches!(self.peek(), Token::Number(..)) {
                    SortColumn::Position(self.nonnegative_integer()?)
                } else {
                    SortColumn::Name(self.ident()?)
                };
                let all = matches!(column, SortColumn::All);
                order.push(self.sort_key(column)?);
                if all || !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        let limit = self
            .keyword("limit")
            .then(|| self.nonnegative_integer())
            .transpose()?;
        Ok(Query {
            terms,
            order,
            limit,
        })
    }
    fn sort_key<C>(&mut self, column: C) -> Result<SortKey<C>> {
        let descending = !self.keyword("asc") && self.keyword("desc");
        let nulls_first = self.keyword("nulls")
            && if self.keyword("first") {
                true
            } else {
                self.require("last")?;
                false
            };
        Ok(SortKey {
            column,
            descending,
            nulls_first,
        })
    }
    fn nonnegative_integer(&mut self) -> Result<usize> {
        if let Some(Token::Number(n, false)) = self.tokens.next()
            && let Ok(n) = n.parse::<i64>()
            && let Ok(n) = usize::try_from(n)
        {
            return Ok(n);
        }
        Err("expected nonnegative integer".into())
    }
    fn values(&mut self) -> Result<Term> {
        let mut rows = vec![];
        loop {
            self.expect(Token::LParen)?;
            let mut row = vec![];
            loop {
                row.push(self.expr(0, 0)?);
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
    fn join_kind(&mut self) -> Result<Option<Join>> {
        if self.keyword("asof") {
            let kind = if self.keyword("left") {
                self.keyword("outer");
                Join::AsofLeft
            } else {
                self.keyword("inner");
                Join::AsofInner
            };
            self.require("join")?;
            return Ok(Some(kind));
        }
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
        let mut sources = vec![];
        if self.keyword("from") {
            loop {
                let first = self.source(depth)?;
                let mut joins = vec![];
                while let Some(kind) = self.join_kind()? {
                    let right = self.source(depth)?;
                    let on = if kind == Join::Cross {
                        None
                    } else {
                        self.require("on")?;
                        Some(self.expr(0, 0)?)
                    };
                    joins.push((kind, right, on));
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
        } else if self.function("range") {
            let mut args = vec![self.expr(0, 0)?];
            while args.len() < 3 && self.eat(Token::Comma) {
                args.push(self.expr(0, 0)?);
            }
            self.expect(Token::RParen)?;
            Relation::Range(args)
        } else if self.keyword("values") {
            Relation::Derived(Query {
                terms: vec![self.values()?],
                ..Query::default()
            })
        } else {
            Relation::Table(self.ident()?)
        };
        let alias = self.alias()?.map(|a| a.to_ascii_lowercase());
        let mut columns = vec![];
        if alias.is_some() && self.eat(Token::LParen) {
            loop {
                columns.push(self.ident()?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        }
        Ok(Source {
            relation,
            alias,
            columns,
        })
    }
}

const MAX_TOP_N: usize = 64;

fn order_by<'a>(
    order: &'a [SortKey],
    branches: &[Vec<String>],
    untyped: &[super::Row],
) -> Result<impl Fn(&super::Row, &super::Row) -> std::cmp::Ordering + use<'a>> {
    let mut keys = vec![];
    for key in order {
        for slot in key.resolve(branches)? {
            // VALUES and UNION ALL may mix incomparable types.
            let mut sample = None;
            for value in untyped
                .iter()
                .map(|row| &row[slot])
                .filter(|v| **v != Value::Null)
            {
                value.compare(sample.get_or_insert(value))?;
            }
            keys.push((slot, key));
        }
    }
    Ok(move |a: &super::Row, b: &super::Row| {
        for &(slot, key) in &keys {
            let ord = key.compare(&a[slot], &b[slot]);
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
    fn direct_scan(&self) -> Option<&str> {
        if let [
            Term::Select {
                items,
                sources,
                filter: None,
                group: None,
            },
        ] = self.terms.as_slice()
            && matches!(items.as_slice(), [Item::Star])
            && let [from] = sources.as_slice()
            && from.joins.is_empty()
            && from.first.columns.is_empty()
            && let Relation::Table(name) = &from.first.relation
        {
            Some(name)
        } else {
            None
        }
    }
}

impl Catalog {
    pub(super) fn run(&mut self, stmt: Statement) -> Result<Output> {
        match stmt {
            Statement::Threads(value) => self.threads.set(value)?,
            Statement::Read(q) => return Ok(self.query(q)?.data),
            Statement::CreateAs(display_name, q) => {
                let name = display_name.to_ascii_lowercase();
                if self.tables.contains_key(&name) {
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
                let defaults = vec![(Value::Null, None); table.types.len()];
                self.tables.insert(
                    name,
                    Arc::new(StoredTable::new(display_name, table, defaults)),
                );
            }
            Statement::Create(display_name, names, types, defaults, constraints) => {
                let name = display_name.to_ascii_lowercase();
                if self.tables.contains_key(&name) {
                    return Err(format!("table {name} already exists"));
                }
                let defaults = defaults
                    .into_iter()
                    .zip(&types)
                    .map(|(expr, ty)| mutation::default_value(expr, *ty))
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
            }
            Statement::Mutate(name, change) => self.mutate(name, change)?,
            Statement::Insert(name, columns, q, skip_conflicts) => {
                let data = self.query(q)?.data;
                let table = self
                    .tables
                    .get_mut(&name)
                    .ok_or_else(|| format!("unknown table {name}"))?;
                Arc::make_mut(table).insert(columns, data, skip_conflicts)?;
            }
        }
        Ok(Output::default())
    }
    fn query(&self, q: Query) -> Result<Table> {
        // Stored columns are already cast. For a direct scan, keep references
        // to the winners instead of cloning the table before sorting it.
        if let Some(k @ 0..=MAX_TOP_N) = q.limit
            && !q.order.is_empty()
            && let Some(name) = q.direct_scan()
            && let Some(stored) = self.tables.get(name)
        {
            let table = &stored.table;
            let rows = &table.data.rows;
            if rows.len() > MAX_PRODUCT_ROWS {
                return Err("cross product limit".into());
            }
            let compare = order_by(&q.order, std::slice::from_ref(&table.data.names), &[])?;
            return Ok(Table {
                types: table.types.clone(),
                data: Output {
                    names: table.data.names.clone(),
                    rows: top_n(rows.iter(), k, |a, b| compare(a, b))
                        .into_iter()
                        .cloned()
                        .collect(),
                },
            });
        }
        let mut result = Output::default();
        let mut types: Vec<Type> = vec![];
        let mut branches: Vec<Vec<String>> = vec![];
        let union = q.terms.len() > 1;
        for term in q.terms {
            let Table {
                types: branch_types,
                data,
            } = match term {
                Term::ShowTables => self.show_tables(),
                Term::Describe(name) => self.describe(&name)?,
                Term::Values(rows) => {
                    let width = rows[0].len();
                    let mut types = vec![Type::Null; width];
                    let mut data = Output {
                        names: (0..width).map(|i| format!("col{i}")).collect(),
                        rows: vec![],
                    };
                    for row in rows {
                        if row.len() != width {
                            return Err("inconsistent VALUES width".into());
                        }
                        data.rows
                            .push(row.iter().map(|x| x.eval(&[])).collect::<Result<_>>()?);
                        for (ty, expr) in types.iter_mut().zip(row) {
                            *ty = ty.common(expr.ty(&[]));
                        }
                    }
                    Table { types, data }
                }
                Term::Select {
                    items,
                    sources,
                    filter,
                    group,
                } => self.select(items, sources, filter, group, result.rows.len())?,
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
                    *ty = ty.common(other);
                }
            }
            branches.push(data.names);
            if result.rows.is_empty() {
                result.rows = data.rows;
            } else {
                result.rows.extend(data.rows);
            }
        }
        if !q.order.is_empty() {
            let compare = order_by(&q.order, &branches, &result.rows)?;
            match q.limit {
                Some(0) => {}
                Some(k) if k <= MAX_TOP_N && k < result.rows.len() => {
                    result.rows = top_n(result.rows.into_iter(), k, compare);
                }
                _ => result.rows.sort_by(compare),
            }
        }
        if let Some(limit) = q.limit {
            result.rows.truncate(limit);
        }
        // A batch keeps each result alive, even after grouping or LIMIT drops most rows.
        if result.rows.len() < result.rows.capacity() / 2 {
            result.rows.shrink_to_fit();
        }
        result.names = branches.remove(0);
        Ok(Table {
            types,
            data: result,
        })
    }
    fn scan(&self, source: Source) -> Result<Input> {
        let qualifier = source.qualifier().map(str::to_owned);
        let mut data = match source.relation {
            Relation::Table(n) => self
                .tables
                .get(&n)
                .ok_or_else(|| format!("unknown table {n}"))?
                .table
                .clone(),
            Relation::Derived(q) => self.query(q)?,
            Relation::Range(args) => range(args, &self.threads)?,
        };
        if source.columns.len() > data.data.names.len() {
            return Err("too many column aliases".into());
        }
        for (i, name) in data.data.names.iter_mut().enumerate() {
            if let Some(alias) = source.columns.get(i) {
                *name = alias.clone()
            }
        }
        if data.data.rows.len() > MAX_PRODUCT_ROWS {
            return Err("cross product limit".into());
        }
        Ok(Input {
            names: data
                .data
                .names
                .into_iter()
                .map(|n| (qualifier.clone(), n))
                .collect(),
            columns: data.types,
            rows: data.data.rows,
        })
    }
    fn scan_sources(&self, sources: Vec<FromItem>) -> Result<Input> {
        let mut input: Option<Input> = None;
        for source in sources {
            let mut chain = self.scan(source.first)?;
            for (kind, right, on) in source.joins {
                chain.join(kind, self.scan(right)?, on)?;
            }
            if let Some(left) = &mut input {
                left.join(Join::Cross, chain, None)?;
            } else {
                input = Some(chain);
            }
        }
        Ok(input.unwrap_or_else(|| Input {
            names: vec![],
            columns: vec![],
            rows: vec![vec![]],
        }))
    }
    fn select(
        &self,
        items: Vec<Item>,
        sources: Vec<FromItem>,
        mut filter: Option<Expr>,
        group: Option<Expr>,
        prior_rows: usize,
    ) -> Result<Table> {
        let mut types = vec![];
        let Input {
            names,
            columns,
            rows,
        } = self.scan_sources(sources)?;
        if let Some(x) = &mut filter {
            x.bind(&names)?
        }
        let group = if let Some(mut key) = group {
            key.bind(&names)?;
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
        for item in items {
            match item {
                Item::Window(mut window, alias) => {
                    for key in &mut window.keys {
                        key.column.bind(&names)?;
                    }
                    out.names
                        .push(alias.unwrap_or_else(|| format!("expr{}", exprs.len())));
                    windows.push((exprs.len(), window));
                    exprs.push(Expr::Literal(Value::Null));
                    types.push(Type::Int);
                }
                Item::Aggregate(mut agg, alias) => {
                    out.names.push(
                        alias
                            .map(|a| a.to_ascii_lowercase())
                            .unwrap_or_else(|| format!("expr{}", exprs.len())),
                    );
                    agg.arg.bind(&names)?;
                    types.push(agg.result_type(agg.arg.ty(&columns))?);
                    exprs.push(Expr::Literal(if agg.kind == AggregateKind::Count {
                        Value::Int(0)
                    } else {
                        Value::Null
                    }));
                    // Extrema are duplicate-insensitive, so don't retain their inputs.
                    let seen = (agg.distinct
                        && !matches!(agg.kind, AggregateKind::Min | AggregateKind::Max))
                    .then(Distinct::default);
                    aggregates.push((exprs.len() - 1, agg, seen));
                }
                Item::Star => {
                    if names.is_empty() {
                        return Err("star requires a source".into());
                    }
                    for (i, (_, n)) in names.iter().enumerate() {
                        out.names.push(n.clone());
                        exprs.push(Expr::Slot(i));
                        types.push(columns[i]);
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
                    x.bind(&names)?;
                    types.push(x.ty(&columns));
                    exprs.push(x);
                }
            }
        }
        let project = |row: &[Value]| -> Result<super::Row> {
            let mut values = Vec::with_capacity(exprs.len());
            for expr in &exprs {
                values.push(expr.eval(row)?);
            }
            Ok(values)
        };
        if !windows.is_empty() && (group.is_some() || !aggregates.is_empty()) {
            return Err("ranking over grouped results requires a derived table".into());
        }
        if let Some(slot) = group {
            if columns[slot] == Type::Mixed {
                return Err("unsupported mixed GROUP BY types".into());
            }
            if !exprs.iter().all(|x| x.depends_only_on(slot)) {
                return Err("ungrouped column in projection".into());
            }
        } else if !aggregates.is_empty() {
            if aggregates.len() != exprs.len() {
                return Err("mixed aggregate and scalar projections not supported".into());
            }
            out.rows.push(project(&[])?);
        }
        // Reject a known oversized UNION before widening its next branch.
        if filter.is_none() && group.is_none() && aggregates.is_empty() {
            check_union_size(prior_rows, rows.len())?;
        }
        if !windows.is_empty() {
            let mut selected = Vec::new();
            for row in rows.iter() {
                if let Some(x) = &filter
                    && !x.matches_filter(row)?
                {
                    continue;
                }
                selected.push(row);
            }
            check_union_size(prior_rows, selected.len())?;
            for row in &selected {
                out.rows.push(project(row)?);
            }
            for (slot, window) in windows {
                window.apply(&selected, &mut out.rows, slot)?;
            }
            return Ok(Table { types, data: out });
        }
        // Identity projections can reuse the scan, unless grouping must widen the key.
        if filter.is_none()
            && exprs.len() == columns.len()
            && exprs
                .iter()
                .enumerate()
                .all(|(i, expr)| matches!(expr, Expr::Slot(j) if *j == i))
            && group.is_none_or(|slot| columns[slot] != Type::Double)
        {
            out.rows = rows;
            if let Some(slot) = group {
                let mut seen = HashSet::new();
                // Avoid holding both old and new key tables at peak worker memory.
                seen.try_reserve(out.rows.len())
                    .map_err(|_| "GROUP BY allocation failed")?;
                out.rows
                    .retain(|row| seen.insert(GroupKey::new(&row[slot])));
            }
            return Ok(Table { types, data: out });
        }
        if group.is_none() && aggregates.is_empty() {
            out.rows = rows;
            self.threads.for_rows(&mut out.rows, |_, chunk| {
                for row in chunk {
                    if let Some(x) = &filter
                        && !x.matches_filter(row)?
                    {
                        // A projection always has at least one column.
                        *row = Vec::new();
                    } else {
                        *row = project(row)?;
                    }
                }
                Ok(())
            })?;
            if filter.is_some() {
                out.rows.retain(|row| !row.is_empty());
            }
            return Ok(Table { types, data: out });
        }
        let mut groups = HashMap::new();
        for mut row in rows {
            if let Some(x) = &filter
                && !x.matches_filter(&row)?
            {
                continue;
            }
            let index = if let Some(slot) = group {
                match groups.entry(GroupKey::new(&row[slot])) {
                    Entry::Occupied(e) => *e.get(),
                    Entry::Vacant(e) => {
                        // Widen only the projected key, not filter or aggregate inputs.
                        let key = row[slot].clone();
                        if columns[slot] == Type::Double {
                            row[slot] = key.clone().cast(Type::Double)?;
                        }
                        out.rows.push(project(&row)?);
                        row[slot] = key;
                        *e.insert(out.rows.len() - 1)
                    }
                }
            } else {
                0
            };
            for (i, agg, seen) in &mut aggregates {
                let value = agg.arg.eval(&row)?;
                if value == Value::Null {
                    continue;
                }
                if let Some(seen) = seen
                    && !seen.insert(index, &value)?
                {
                    continue;
                }
                agg.update(&mut out.rows[index][*i], value, types[*i])?;
            }
        }
        for (i, agg, _) in aggregates {
            if types[i] == Type::Double
                && (group.is_some() || agg.distinct || agg.kind == AggregateKind::Max)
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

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
    Text(String),
    Number(u64),
}

impl GroupKey {
    fn new(value: &Value) -> Self {
        let n = match value {
            Value::Null => return Self::Null,
            Value::Bool(b) => return Self::Bool(*b),
            Value::Text(s) => return Self::Text(s.clone()),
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
    QualifiedStar(String),
}
pub(super) enum Aggregate {
    Count(Option<Expr>),
    Min(Expr),
    Sum(Expr),
}
impl Aggregate {
    fn update(&self, state: &mut Value, row: &[Value], result_type: Type) -> Result<()> {
        match self {
            Self::Count(arg) => {
                if let Some(x) = arg
                    && x.eval(row)? == Value::Null
                {
                    return Ok(());
                }
                *state = state.clone().binary(&Token::Plus, Value::Int(1))?;
            }
            Self::Sum(x) => {
                let value = x.eval(row)?;
                if value != Value::Null {
                    let value = value.cast(result_type)?;
                    *state = if *state == Value::Null {
                        value
                    } else {
                        state.clone().binary(&Token::Plus, value)?
                    };
                }
            }
            Self::Min(x) => {
                let value = x.eval(row)?;
                if value != Value::Null && (*state == Value::Null || value.compare(state)?.is_lt())
                {
                    *state = value;
                }
            }
        }
        Ok(())
    }
}
pub(super) struct FromItem {
    first: Source,
    joins: Vec<(Join, Source, Condition)>,
}

enum Condition {
    Cross,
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

struct Input {
    names: Vec<super::Binding>,
    columns: Vec<Type>,
    rows: Vec<super::Row>,
}

impl Input {
    fn join(&mut self, kind: Join, mut right: Input, condition: Condition) -> Result<()> {
        let left_width = self.columns.len();
        let right_width = right.columns.len();
        let left_names = self.names.len();
        let existence = matches!(kind, Join::Semi | Join::Anti);
        let mut predicates = vec![];
        let mut coalesce = vec![];
        self.columns.extend_from_slice(&right.columns);
        match condition {
            Condition::Cross => (),
            Condition::On(expr) => predicates.push(expr),
            Condition::Using(keys) => {
                for key in keys {
                    let (li, l) = super::Binding::lookup(&self.names, &None, &key)?;
                    let (ri, r) = super::Binding::lookup(&right.names, &None, &key)?;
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
            }
        }
        self.names
            .extend(right.names.into_iter().map(|b| b.offset(left_width)));
        for expr in &mut predicates {
            expr.bind(&self.names)?;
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
        for mut left in self.rows.drain(..) {
            let mut matched = false;
            for (i, r) in right.rows.iter().enumerate() {
                left.extend_from_slice(r);
                let mut hit = true;
                for expr in &predicates {
                    if !expr.matches_filter(&left)? {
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
                    } else if matches!(
                        self.tokens.as_slice(),
                        [Token::Word(_), Token::Period, Token::Mul, ..]
                    ) {
                        let table = self.ident()?;
                        self.expect(Token::Period)?;
                        self.expect(Token::Mul)?;
                        items.push(Item::QualifiedStar(table))
                    } else if self.function("count") {
                        let arg = if self.eat(Token::Mul) || self.peek() == &Token::RParen {
                            None
                        } else {
                            Some(self.expr(0, 0)?)
                        };
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(Aggregate::Count(arg), self.alias()?))
                    } else if self.function("sum") {
                        let arg = self.expr(0, 0)?;
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(Aggregate::Sum(arg), self.alias()?))
                    } else if self.function("min") {
                        let arg = self.expr(0, 0)?;
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(Aggregate::Min(arg), self.alias()?))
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
        let mut sources = vec![];
        if self.keyword("from") {
            loop {
                let first = self.source(depth)?;
                let mut joins = vec![];
                while let Some(kind) = self.join_kind()? {
                    let right = self.source(depth)?;
                    let condition = self.join_condition(kind)?;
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
                .enumerate()
                .map(|(i, n)| super::Binding::new(qualifier.clone(), n, i))
                .collect(),
            columns: data.types,
            rows: data.data.rows,
        })
    }
    fn scan_sources(&self, sources: Vec<FromItem>) -> Result<Input> {
        let mut input: Option<Input> = None;
        for source in sources {
            let mut chain = self.scan(source.first)?;
            for (kind, right, condition) in source.joins {
                chain.join(kind, self.scan(right)?, condition)?;
            }
            if let Some(left) = &mut input {
                left.join(Join::Cross, chain, Condition::Cross)?;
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
                    match &mut agg {
                        Aggregate::Count(arg) => {
                            if let Some(x) = arg {
                                x.bind(&names)?;
                            }
                            exprs.push(Expr::Literal(Value::Int(0)));
                            types.push(Type::Int);
                        }
                        Aggregate::Sum(x) => {
                            x.bind(&names)?;
                            exprs.push(Expr::Literal(Value::Null));
                            types.push(match x.ty(&columns) {
                                Type::Float | Type::Double => Type::Double,
                                Type::Int | Type::Null => Type::Int,
                                _ => return Err("expected number in SUM".into()),
                            });
                        }
                        Aggregate::Min(x) => {
                            x.bind(&names)?;
                            exprs.push(Expr::Literal(Value::Null));
                            types.push(x.ty(&columns));
                        }
                    }
                    aggregates.push((exprs.len() - 1, agg));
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
            for (i, agg) in &aggregates {
                agg.update(&mut out.rows[index][*i], &row, types[*i])?;
            }
        }
        if group.is_some() {
            for (i, _) in aggregates {
                if types[i] == Type::Double {
                    for row in &mut out.rows {
                        row[i] = row[i].clone().cast(Type::Double)?;
                    }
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

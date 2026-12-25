mod mutation;
pub(super) mod stats;
use super::{Expr, Output, Parser, Result, Session, Token, Type, Value};
use mutation::Mutation;
pub(super) use mutation::StoredTable;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, hash_map::Entry};

#[derive(Hash, PartialEq, Eq)]
enum GroupKey {
    Null,
    Bool(bool),
    Date(super::Date),
    Timestamp(super::Timestamp),
    Text(String),
    List(Vec<GroupKey>),
    Struct(Vec<GroupKey>),
    // Keep exact keys without imposing i128 alignment on the entire hash table.
    Integer([u8; 16]),
    BigNum(Box<num_bigint::BigInt>),
    Decimal(Box<num_bigint::BigInt>, u32),
    Number(u64),
}

impl GroupKey {
    fn new(value: &Value, ty: Type) -> Self {
        let n = match value {
            Value::Null => return Self::Null,
            Value::Bool(b) => return Self::Bool(*b),
            Value::Date(d) => return Self::Date(*d),
            Value::Timestamp(t) => return Self::Timestamp(*t),
            Value::Text(s) => return Self::Text(s.clone()),
            Value::Struct(s) => {
                return Self::Struct(s.values.iter().map(|v| Self::new(v, v.ty())).collect());
            }
            Value::List(l) => {
                return Self::List(l.values.iter().map(|v| Self::new(v, v.ty())).collect());
            }
            Value::Decimal(d) if ty != Type::Double => {
                return Self::Decimal(Box::new(d.coefficient.clone()), d.scale);
            }
            Value::BigNum(n) => return Self::BigNum(n.clone()),
            Value::Float(n) => f64::from(*n),
            Value::Real(n) => *n,
            _ if ty == Type::Double => value.real().unwrap(),
            Value::UHugeInt(n) => return Self::Integer(n.to_ne_bytes()),
            _ => return Self::Integer(value.integer().unwrap().to_ne_bytes()),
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
    let ordered = match &ty {
        Type::Text => ordered_unique(&rows, slot, text_key, &mut emit),
        Type::UHugeInt => ordered_unique(&rows, slot, Value::unsigned, &mut emit),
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
        if unique.len() == rows.len() {
            return Ok(rows.into_owned());
        }
        return Ok(match rows {
            Cow::Borrowed(input) => unique.into_iter().map(|i| input[i].clone()).collect(),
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
    rows.retain(|row| seen.insert(GroupKey::new(&row[slot], ty.clone())));
    Ok(rows)
}

const MAX_PRODUCT_ROWS: usize = 1_000_000;

#[derive(Clone, Default)]
pub(super) struct Table {
    types: Vec<Type>,
    data: Output,
}

pub(super) enum Statement {
    SetNullOrder(NullOrder),
    Create(String, Vec<String>, Vec<Type>, Vec<Option<Expr>>),
    CreateAs(String, Query),
    Insert(String, Option<Vec<String>>, Query),
    Mutate(String, Mutation),
    Read(Query),
}
#[derive(Default)]
pub(super) struct Query {
    terms: Vec<Term>,
    order: Vec<SortKey>,
    limit: Option<usize>,
}
struct SortKey {
    column: SortColumn,
    descending: bool,
    nulls_first: Option<bool>,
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
    fn parse(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "nulls_first" | "nulls first" | "null first" | "first" => Ok(Self::First),
            "nulls_last" | "nulls last" | "null last" | "last" => Ok(Self::Last),
            "nulls_first_on_asc_last_on_desc" | "sqlite" | "mysql" => Ok(Self::FirstOnAsc),
            "nulls_last_on_asc_first_on_desc" | "postgres" => Ok(Self::FirstOnDesc),
            _ => Err(format!("Unrecognized parameter for option NULL_ORDER \"{value}\"").into()),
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
enum SortColumn {
    Field(Box<Expr>),
    Hidden(usize),
    All,
    Name(String),
    Position(usize),
}

impl SortKey {
    fn resolve(&self, branches: &[Vec<String>]) -> Result<std::ops::Range<usize>> {
        let index = match &self.column {
            SortColumn::Field(_) => return Err("unsupported ORDER BY field".into()),
            SortColumn::Hidden(i) => *i,
            SortColumn::All => return Ok(0..branches[0].len()),
            SortColumn::Position(n) if (1..=branches[0].len()).contains(n) => n - 1,
            SortColumn::Position(_) => return Err("ORDER BY position out of range".into()),
            SortColumn::Name(name) => {
                let mut slot = None;
                for names in branches {
                    for (i, n) in names.iter().enumerate() {
                        if n == name && slot.replace(i).is_some_and(|old| old != i) {
                            return Err(format!("ambiguous ORDER BY column {name}").into());
                        }
                    }
                }
                slot.ok_or_else(|| format!("unknown ORDER BY column {name}"))?
            }
        };
        Ok(index..index + 1)
    }

    fn compare(&self, a: &Value, b: &Value, ty: &Type, nulls_first: bool) -> std::cmp::Ordering {
        let (a_null, b_null) = (a == &Value::Null, b == &Value::Null);
        if a_null || b_null {
            return if nulls_first {
                b_null.cmp(&a_null)
            } else {
                a_null.cmp(&b_null)
            };
        }
        // Compare mixed numeric keys at a single width without rounding stored values.
        let exact =
            |v: &Value| v.ty().integer() || matches!(v, Value::BigNum(_) | Value::Decimal(_));
        let order = if ty == &Type::Timestamp {
            a.as_timestamp()
                .expect("validated timestamp")
                .cmp(&b.as_timestamp().expect("validated timestamp"))
        } else if ty == &Type::Double && exact(a) && exact(b) {
            a.real().unwrap().partial_cmp(&b.real().unwrap()).unwrap()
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
pub(super) enum Term {
    Values(Vec<Vec<Expr>>),
    Select {
        items: Vec<Item>,
        sources: Vec<FromItem>,
        filter: Option<Expr>,
        group: Option<Expr>,
    },
}
pub(super) enum Item {
    Star,
    Expression(Expr, Option<String>),
    Aggregate(Aggregate, Option<String>),
}
pub(super) enum Aggregate {
    Count(Option<Expr>),
    CountDistinct(Expr, Box<Distinct>),
    Min(Expr),
    Max(Expr),
    Sum(Expr),
    List(Expr, super::list::Budget),
}
pub(super) struct Distinct {
    ty: Type,
    seen: HashSet<(usize, GroupKey)>,
}

impl Aggregate {
    // Direct column reductions can borrow values instead of evaluating and
    // cloning a scalar for each input row.
    fn reduce(&self, rows: &[super::Row], columns: &[Type]) -> Option<Value> {
        let result = match self {
            Self::Count(None) => Value::BigInt(rows.len() as i64),
            Self::Count(Some(Expr::Slot(i))) => {
                let mut n = 0;
                for row in rows {
                    n += i64::from(!matches!(row[*i], Value::Null));
                }
                Value::BigInt(n)
            }
            Self::Sum(Expr::Slot(i))
                if columns[*i].integer()
                    && !matches!(columns[*i], Type::HugeInt | Type::UHugeInt) =>
            {
                // Even a million i64 values fit in i128.
                let mut sum = 0i128;
                let mut any = false;
                for row in rows {
                    match row[*i] {
                        Value::Null => continue,
                        Value::TinyInt(n) => sum += i128::from(n),
                        Value::SmallInt(n) => sum += i128::from(n),
                        Value::Int(n) => sum += i128::from(n),
                        Value::BigInt(n) => sum += i128::from(n),
                        Value::UTinyInt(n) => sum += i128::from(n),
                        Value::USmallInt(n) => sum += i128::from(n),
                        Value::UInt(n) => sum += i128::from(n),
                        Value::UBigInt(n) => sum += i128::from(n),
                        _ => return None,
                    }
                    any = true;
                }
                if any {
                    Value::HugeInt(sum)
                } else {
                    Value::Null
                }
            }
            Self::Min(Expr::Slot(i)) | Self::Max(Expr::Slot(i)) if columns[*i] == Type::Text => {
                let mut best: Option<&str> = None;
                let less = matches!(self, Self::Min(_));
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
            Self::CountDistinct(Expr::Slot(i), _) if columns[*i] == Type::Text => {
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

    fn update(&mut self, state: &mut Value, ty: Type, row: &[Value], group: usize) -> Result<()> {
        match self {
            Self::List(x, budget) => {
                let value = x.eval(row)?.cast(ty.child()?)?;
                budget.charge(&value)?;
                if *state == Value::Null {
                    *state = super::List::build(ty, vec![])?;
                }
                let Value::List(l) = state else {
                    unreachable!()
                };
                let l = std::sync::Arc::make_mut(l);
                l.values
                    .try_reserve(1)
                    .map_err(|_| "not enough memory for LIST")?;
                l.values.push(value);
            }
            Self::Count(_) | Self::CountDistinct(..) => {
                if let Self::Count(Some(x)) | Self::CountDistinct(x, _) = self {
                    let value = x.eval(row)?;
                    if value == Value::Null {
                        return Ok(());
                    }
                    if let Self::CountDistinct(_, distinct) = self {
                        distinct
                            .seen
                            .try_reserve(1)
                            .map_err(|_| "not enough memory for COUNT DISTINCT")?;
                        let key = match value {
                            Value::Text(text) => GroupKey::Text(text),
                            _ => GroupKey::new(&value, distinct.ty.clone()),
                        };
                        if !distinct.seen.insert((group, key)) {
                            return Ok(());
                        }
                    }
                }
                let Value::BigInt(n) = state else {
                    unreachable!()
                };
                *n = n.checked_add(1).ok_or("integer overflow")?;
            }
            Self::Sum(x) => {
                let value = match x.eval(row)? {
                    Value::Null => return Ok(()),
                    Value::Bool(b) => Value::HugeInt(i128::from(b)),
                    value => value,
                };
                if *state == Value::Null {
                    *state = value.cast(ty)?;
                } else {
                    match state {
                        Value::HugeInt(total) => {
                            let n = value.integer().ok_or("expected integer in SUM")?;
                            *total = total.checked_add(n).ok_or_else(|| {
                                super::Error::Overflow("Overflow in HUGEINT addition".into())
                            })?;
                        }
                        Value::UHugeInt(total) => {
                            let n = value.unsigned().ok_or("expected unsigned integer in SUM")?;
                            *total = total.checked_add(n).ok_or_else(|| {
                                super::Error::Overflow("Overflow in UHUGEINT addition".into())
                            })?;
                        }
                        Value::Decimal(total) => {
                            total.coefficient += value.scaled(total.scale)?;
                        }
                        Value::BigNum(total) => {
                            let Value::BigNum(n) = value.cast(ty)? else {
                                unreachable!()
                            };
                            **total += *n;
                        }
                        Value::Real(total) => *total += value.real()?,
                        _ => unreachable!(),
                    }
                }
            }
            Self::Min(x) | Self::Max(x) => {
                let value = x.eval(row)?;
                let better = if matches!(self, Self::Min(_)) {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
                if value != Value::Null
                    && (*state == Value::Null || value.compare(state)? == better)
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
    joins: Vec<(Join, Source, Option<Expr>)>,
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

struct Input<'a> {
    names: Vec<(Option<String>, String)>,
    columns: Vec<Type>,
    rows: Cow<'a, [super::Row]>,
}

impl Input<'_> {
    fn join(&mut self, kind: Join, right: Input, mut on: Option<Expr>) -> Result<()> {
        let left_width = self.names.len();
        let right_width = right.names.len();
        self.names.extend(right.names);
        self.columns.extend(right.columns);
        if let Some(expr) = &mut on {
            expr.bind(&self.names, &self.columns)?;
        }
        let existence = matches!(kind, Join::Semi | Join::Anti);
        if existence {
            self.names.truncate(left_width);
            self.columns.truncate(left_width);
        }
        if self.rows.len().saturating_mul(right.rows.len()) > MAX_PRODUCT_ROWS {
            return Err("cross product limit".into());
        }
        let mut rows = vec![];
        let mut matched_right = vec![false; right.rows.len()];
        for mut left in self.rows.to_mut().drain(..) {
            let mut matched = false;
            for (i, r) in right.rows.iter().enumerate() {
                left.extend_from_slice(r);
                let hit = match &on {
                    Some(expr) => expr.matches_filter(&left, false)?,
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
        self.rows = Cow::Owned(rows);
        Ok(())
    }
}

struct Source {
    relation: Relation,
    alias: Option<String>,
    columns: Vec<String>,
}
enum Relation {
    Table(String),
    Derived(Query),
    Range(Vec<Expr>),
}

fn range(args: Vec<Expr>) -> Result<Table> {
    let mut bounds = vec![];
    let mut empty = false;
    for mut arg in args {
        arg.bind(&[], &[])?;
        match arg.eval(&[])? {
            Value::TinyInt(n) => bounds.push(i128::from(n)),
            Value::SmallInt(n) => bounds.push(i128::from(n)),
            Value::Int(n) => bounds.push(i128::from(n)),
            Value::BigInt(n) => bounds.push(i128::from(n)),
            Value::UTinyInt(n) => bounds.push(i128::from(n)),
            Value::USmallInt(n) => bounds.push(i128::from(n)),
            Value::UInt(n) => bounds.push(i128::from(n)),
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
    if len > MAX_PRODUCT_ROWS as i128 {
        return Err("range limit".into());
    }
    let mut rows = Vec::with_capacity(len as usize);
    let mut value = start;
    for _ in 0..len as usize {
        rows.push(vec![Value::BigInt(value as i64)]);
        value += step;
    }
    Ok(Table::range(rows))
}

impl Table {
    fn range(rows: Vec<super::Row>) -> Self {
        Self {
            types: vec![Type::BigInt],
            data: Output {
                names: vec!["range".into()],
                rows,
            },
        }
    }

    fn cast_rows(types: &[Type], rows: &mut [super::Row]) -> Result<()> {
        if let [ty] = types {
            for row in rows {
                if row[0].needs_cast(ty) {
                    row[0] = row[0].clone().cast(ty.clone())?;
                }
            }
            return Ok(());
        }
        for row in rows {
            for (v, t) in row.iter_mut().zip(types) {
                if v.needs_cast(t) {
                    *v = v.clone().cast(t.clone())?;
                }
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
            Err(format!("expected {k}").into())
        }
    }
    pub(super) fn ident(&mut self) -> Result<String> {
        match self.tokens.next() {
            Some(Token::Word(w)) => Ok(w.value.to_ascii_lowercase()),
            _ => Err("expected identifier".into()),
        }
    }
    fn alias(&mut self) -> Result<Option<String>> {
        if self.keyword("as")
            || matches!(self.peek(),Token::Word(w) if w.quote_style.is_some() || w.keyword==sqlparser::keywords::Keyword::NoKeyword)
        {
            Ok(Some(self.ident()?))
        } else {
            Ok(None)
        }
    }
    fn null_order_name(&mut self) -> Result<()> {
        let name = self.ident()?;
        if !matches!(name.as_str(), "default_null_order" | "null_order") {
            return Err(format!("unsupported setting {name}").into());
        }
        Ok(())
    }

    fn set_null_order(&mut self, pragma: bool) -> Result<Statement> {
        self.null_order_name()?;
        if pragma || !self.keyword("to") {
            self.expect(Token::Eq)?;
        }
        let order = match self.tokens.next() {
            Some(Token::SingleQuotedString(s)) => NullOrder::parse(&s)?,
            Some(Token::Word(w)) => NullOrder::parse(&w.value)?,
            _ => return Err("expected null order".into()),
        };
        Ok(Statement::SetNullOrder(order))
    }

    pub(super) fn statement(&mut self) -> Result<Statement> {
        if self.keyword("reset") {
            self.keyword("session");
            self.null_order_name()?;
            return Ok(Statement::SetNullOrder(NullOrder::default()));
        }
        if self.keyword("set") {
            self.keyword("session");
            return self.set_null_order(false);
        }
        if self.keyword("pragma") {
            return self.set_null_order(true);
        }
        if self.keyword("create") {
            self.require("table")?;
            let name = self.ident()?;
            if self.keyword("as") {
                return Ok(Statement::CreateAs(name, self.query(0)?));
            }
            self.expect(Token::LParen)?;
            let mut names = vec![];
            let mut types = vec![];
            let mut defaults = vec![];
            loop {
                let col = self.ident()?;
                if names.contains(&col) {
                    return Err(format!("duplicate column {col}").into());
                }
                names.push(col);
                types.push(self.ty()?);
                defaults.push(self.column_default()?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
            Ok(Statement::Create(name, names, types, defaults))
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
            Ok(Statement::Insert(name, columns, self.query(0)?))
        } else if self.keyword("update") {
            let name = self.ident()?;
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
            Ok(Statement::Mutate(
                name,
                Mutation::Update(assignments, self.filter()?),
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
                    } else if self.function("count") {
                        let count = if self.keyword("distinct") {
                            Aggregate::CountDistinct(
                                self.expr(0, 0)?,
                                Box::new(Distinct {
                                    ty: Type::Null,
                                    seen: HashSet::new(),
                                }),
                            )
                        } else if self.eat(Token::Mul) || self.peek() == &Token::RParen {
                            Aggregate::Count(None)
                        } else {
                            Aggregate::Count(Some(self.expr(0, 0)?))
                        };
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(count, self.alias()?))
                    } else if self.function("list") || self.function("array_agg") {
                        let arg = self.expr(0, 0)?;
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(
                            Aggregate::List(arg, Default::default()),
                            self.alias()?,
                        ))
                    } else if self.function("sum") {
                        let arg = self.expr(0, 0)?;
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(Aggregate::Sum(arg), self.alias()?))
                    } else if self.function("max") {
                        let arg = self.expr(0, 0)?;
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(Aggregate::Max(arg), self.alias()?))
                    } else if self.function("min") {
                        let arg = self.expr(0, 0)?;
                        self.expect(Token::RParen)?;
                        items.push(Item::Aggregate(Aggregate::Min(arg), self.alias()?))
                    } else {
                        items.push(Item::Expression(self.expr(0, 0)?, self.alias()?))
                    }
                    if !self.eat(Token::Comma) {
                        break;
                    }
                }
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
                } else if matches!(self.peek(), Token::LParen | Token::LBrace | Token::LBracket)
                    || matches!(
                        self.tokens.as_slice().get(1),
                        Some(Token::Period | Token::LBracket | Token::LParen)
                    )
                {
                    let expr = self.expr(0, 0)?;
                    if !matches!(
                        expr,
                        Expr::StructCall(
                            super::StructFn::Extract
                                | super::StructFn::ExtractAt
                                | super::StructFn::Subscript,
                            ..
                        ) | Expr::Column(Some(_), _)
                    ) {
                        return Err("expected ORDER BY field".into());
                    }
                    SortColumn::Field(Box::new(expr))
                } else {
                    SortColumn::Name(self.ident()?)
                };
                let descending = !self.keyword("asc") && self.keyword("desc");
                let nulls_first = if !self.keyword("nulls") {
                    None
                } else if self.keyword("first") {
                    Some(true)
                } else {
                    self.require("last")?;
                    Some(false)
                };
                let all = matches!(column, SortColumn::All);
                order.push(SortKey {
                    column,
                    descending,
                    nulls_first,
                });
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
        let alias = self.alias()?;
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

impl Session {
    pub(super) fn run(&mut self, stmt: Statement) -> Result<Output> {
        match stmt {
            Statement::SetNullOrder(order) => self.default_null_order = order,
            Statement::Read(q) => return Ok(self.query(q)?.data),
            Statement::CreateAs(name, q) => {
                if self.tables.contains_key(&name) {
                    return Err(format!("table {name} already exists").into());
                }
                let mut table = self.query(q)?;
                let mut seen = HashSet::new();
                for col in &table.data.names {
                    if !seen.insert(col) {
                        return Err(format!("duplicate column {col}").into());
                    }
                }
                for ty in &mut table.types {
                    match ty {
                        Type::Mixed => return Err("unsupported mixed column types".into()),
                        _ => *ty = ty.stored(),
                    }
                }
                Table::cast_rows(&table.types, &mut table.data.rows)?;
                self.tables.insert(
                    name,
                    StoredTable {
                        defaults: vec![Value::Null; table.types.len()],
                        table,
                    },
                );
            }
            Statement::Create(name, names, types, defaults) => {
                if self.tables.contains_key(&name) {
                    return Err(format!("table {name} already exists").into());
                }
                let defaults = defaults
                    .into_iter()
                    .zip(&types)
                    .map(|(expr, ty)| mutation::default_value(expr, ty.clone()))
                    .collect::<Result<_>>()?;
                self.tables.insert(
                    name,
                    StoredTable {
                        defaults,
                        table: Table {
                            types,
                            data: Output {
                                names,
                                rows: vec![],
                            },
                        },
                    },
                );
            }
            Statement::Mutate(name, change) => self.mutate(name, change)?,
            Statement::Insert(name, columns, q) => {
                let slots = self
                    .tables
                    .get(&name)
                    .ok_or_else(|| format!("unknown table {name}"))?
                    .insert_slots(columns)?;
                let data = self.query_with_target(q, true)?.data;
                self.tables
                    .get_mut(&name)
                    .expect("query cannot remove its target")
                    .insert(slots, data)?;
            }
        }
        Ok(Output::default())
    }
    fn query(&self, q: Query) -> Result<Table> {
        self.query_with_target(q, false)
    }
    fn query_with_target(&self, mut q: Query, insert_target: bool) -> Result<Table> {
        let mut result = Output::default();
        // Use declared types, not the rows surviving LIMIT or a filter.
        #[derive(Default)]
        struct Inputs {
            unsigned: bool,
            bignum: bool,
            decimal: Option<Type>,
            floating: bool,
        }
        impl Inputs {
            fn include(&mut self, ty: Type) {
                self.unsigned |= ty.unsigned();
                self.bignum |= ty == Type::BigNum;
                if matches!(ty, Type::Decimal(..)) {
                    self.decimal = Some(
                        self.decimal
                            .clone()
                            .unwrap_or(Type::Null)
                            .common(ty.clone()),
                    );
                }
                self.floating |= matches!(ty, Type::Float | Type::Double);
            }
        }
        let mut inputs = Vec::<Inputs>::new();
        let mut types: Vec<Type> = vec![];
        let mut branches: Vec<Vec<String>> = vec![];
        let has_values = q.terms.iter().any(|t| matches!(t, Term::Values(_)));
        let single = q.terms.len() == 1;
        for term in q.terms {
            let values = matches!(term, Term::Values(_));
            let Table {
                types: branch_types,
                data,
            } = match term {
                Term::Values(rows) => {
                    let width = rows[0].len();
                    let mut non_literals = vec![Type::Null; width];
                    inputs.resize_with(width, Inputs::default);
                    let mut types = vec![Type::Null; width];
                    let mut data = Output {
                        names: (0..width).map(|i| format!("col{i}")).collect(),
                        rows: vec![],
                    };
                    for mut row in rows {
                        if row.len() != width {
                            return Err("inconsistent VALUES width".into());
                        }
                        for expr in &mut row {
                            expr.bind(&[], &[])?;
                        }
                        data.rows
                            .push(row.iter().map(|x| x.eval(&[])).collect::<Result<_>>()?);
                        for (i, (ty, expr)) in types.iter_mut().zip(row).enumerate() {
                            let t = expr.ty(&[]);
                            if !matches!(expr, Expr::Literal(Value::Text(_))) {
                                non_literals[i] = non_literals[i].clone().common(t.clone());
                            }
                            inputs[i].include(t.clone());
                            *ty = ty.clone().common(t);
                        }
                    }
                    // Bare strings can adopt TIMESTAMP, unlike explicit VARCHAR.
                    for (ty, inferred) in types.iter_mut().zip(non_literals) {
                        if inferred == Type::Timestamp {
                            *ty = inferred;
                        }
                    }
                    Table { types, data }
                }
                Term::Select {
                    items,
                    sources,
                    filter,
                    group,
                } => self.select(
                    items,
                    sources,
                    filter,
                    group,
                    if single { &mut q.order } else { &mut [] },
                )?,
            };
            if branches
                .first()
                .is_some_and(|names| names.len() != data.names.len())
            {
                return Err("UNION width mismatch".into());
            }
            if !values {
                inputs.resize_with(branch_types.len(), Inputs::default);
                for (input, ty) in inputs.iter_mut().zip(&branch_types) {
                    input.include(ty.clone());
                }
            }
            if branches.is_empty() {
                types = branch_types;
            } else {
                for (ty, other) in types.iter_mut().zip(branch_types) {
                    *ty = ty.clone().common(other);
                }
            }
            branches.push(data.names);
            if result.rows.is_empty() {
                result.rows = data.rows;
            } else {
                result.rows.extend(data.rows);
            }
        }
        // Direct inserts cast to the destination without an intermediate
        // BIGNUM or DOUBLE cast, which can be lossy or unsupported.
        if branches.len() > 1 || has_values {
            for (i, input) in inputs.iter().enumerate() {
                // An earlier signed/UHUGEINT pair can select DOUBLE before
                // encountering an exact BIGNUM or DECIMAL type.
                if types[i] == Type::Double && !input.floating {
                    match (input.bignum, input.decimal.clone()) {
                        (true, None) => types[i] = Type::BigNum,
                        (false, Some(decimal)) => types[i] = decimal.common(Type::UHugeInt),
                        _ => {}
                    }
                }
                let ty = types[i].clone();
                if (ty.integer() && ty != Type::TinyInt)
                    || (ty == Type::Timestamp && (!insert_target || !single))
                    || (matches!(ty, Type::List(..) | Type::Struct(..))
                        && (!insert_target || !single))
                    || (!insert_target && matches!(ty, Type::BigNum | Type::Decimal(..)))
                    || (!insert_target
                        && ty == Type::Double
                        && (input.unsigned || input.bignum || input.decimal.is_some()))
                {
                    for row in &mut result.rows {
                        if row[i].ty() != ty {
                            row[i] = row[i].clone().cast(ty.clone())?;
                        }
                    }
                }
            }
        }
        if !q.order.is_empty() {
            let mut keys = vec![];
            for key in &q.order {
                let first = key
                    .nulls_first
                    .unwrap_or_else(|| self.default_null_order.first(key.descending));
                for mut slot in key.resolve(&branches)? {
                    // Direct inserts must keep exact elements for the destination cast.
                    // Sort by a hidden common-typed key when list types differ.
                    let ty = types[slot].clone();
                    if insert_target
                        && single
                        && matches!(ty, Type::List(..) | Type::Struct(..))
                        && result
                            .rows
                            .iter()
                            .any(|r| r[slot] != Value::Null && r[slot].ty() != ty)
                    {
                        for row in &mut result.rows {
                            row.push(row[slot].clone().cast(ty.clone())?);
                        }
                        slot = types.len();
                        types.push(ty);
                    }
                    // UNION ALL and VALUES may contain mixed types. Reject incomparable
                    // keys before handing an infallible comparator to sort_by.
                    let mut sample = None;
                    for value in result
                        .rows
                        .iter()
                        .map(|row| &row[slot])
                        .filter(|v| **v != Value::Null)
                    {
                        // An empty list compares with any list, so a sample alone cannot
                        // prove the remaining child types are mutually comparable.
                        if matches!(value, Value::List(_) | Value::Struct(_))
                            && types[slot] == Type::Mixed
                        {
                            return Err("incompatible list sort types".into());
                        }
                        if matches!(value, Value::BigNum(_) | Value::Decimal(_)) {
                            match types[slot] {
                                Type::Mixed => {
                                    return Err("incompatible exact numeric sort types".into());
                                }
                                Type::Double => {
                                    value.real()?;
                                }
                                _ => {}
                            }
                        }
                        // On direct inserts coerce only the sort key, not the stored value.
                        if types[slot] == Type::Timestamp {
                            value.as_timestamp()?;
                        } else {
                            value.compare(sample.get_or_insert(value))?;
                        }
                    }
                    keys.push((slot, key, first));
                }
            }
            let compare = |a: &super::Row, b: &super::Row| {
                keys.iter()
                    .map(|(i, key, first)| key.compare(&a[*i], &b[*i], &types[*i], *first))
                    .find(|ord| !ord.is_eq())
                    .unwrap_or(std::cmp::Ordering::Equal)
            };
            match q.limit {
                Some(0) => {}
                Some(k) if k <= 64 && k < result.rows.len() => {
                    // Keep a stable, sorted prefix; ties follow earlier rows.
                    let (best, rest) = result.rows.split_at_mut(k);
                    best.sort_by(&compare);
                    for row in rest {
                        if compare(row, &best[k - 1]).is_lt() {
                            let pos = best.partition_point(|r| !compare(row, r).is_lt());
                            best[pos..].rotate_right(1);
                            std::mem::swap(row, &mut best[pos]);
                        }
                    }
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
        if types.len() > result.names.len() {
            types.truncate(result.names.len());
            for row in &mut result.rows {
                row.truncate(result.names.len());
            }
        }
        Ok(Table {
            types,
            data: result,
        })
    }
    fn scan(&self, source: Source) -> Result<Input<'_>> {
        let mut stored_rows = None;
        let (table, qualifier) = match source.relation {
            Relation::Table(n) => (
                {
                    let stored = &self
                        .tables
                        .get(&n)
                        .ok_or_else(|| format!("unknown table {n}"))?
                        .table;
                    stored_rows = Some(stored.data.rows.as_slice());
                    Table {
                        types: stored.types.clone(),
                        data: Output {
                            names: stored.data.names.clone(),
                            rows: vec![],
                        },
                    }
                },
                source.alias.or(Some(n)),
            ),
            Relation::Derived(q) => (self.query(q)?, source.alias),
            Relation::Range(args) => (range(args)?, source.alias.or_else(|| Some("range".into()))),
        };
        let mut names = table.data.names;
        let columns = table.types;
        let rows = match stored_rows {
            Some(input) => Cow::Borrowed(input),
            None => Cow::Owned(table.data.rows),
        };
        if source.columns.len() > names.len() {
            return Err("too many column aliases".into());
        }
        for (i, name) in names.iter_mut().enumerate() {
            if let Some(alias) = source.columns.get(i) {
                *name = alias.clone()
            }
        }
        if rows.len() > MAX_PRODUCT_ROWS {
            return Err("cross product limit".into());
        }
        Ok(Input {
            names: names.into_iter().map(|n| (qualifier.clone(), n)).collect(),
            columns,
            rows,
        })
    }
    fn select(
        &self,
        items: Vec<Item>,
        sources: Vec<FromItem>,
        mut filter: Option<Expr>,
        group: Option<Expr>,
        order: &mut [SortKey],
    ) -> Result<Table> {
        let mut types = vec![];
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
        let Input {
            names,
            columns,
            rows,
        } = input.unwrap_or_else(|| Input {
            names: vec![],
            columns: vec![],
            rows: Cow::Owned(vec![vec![]]),
        });
        if let Some(x) = &mut filter {
            x.bind(&names, &columns)?
        }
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
        for item in items {
            match item {
                Item::Aggregate(mut agg, alias) => {
                    out.names
                        .push(alias.unwrap_or_else(|| format!("expr{}", exprs.len())));
                    match &mut agg {
                        Aggregate::Count(arg) => {
                            if let Some(x) = arg {
                                x.bind(&names, &columns)?;
                            }
                            exprs.push(Expr::Literal(Value::BigInt(0)));
                            types.push(Type::BigInt);
                        }
                        Aggregate::CountDistinct(x, distinct) => {
                            x.bind(&names, &columns)?;
                            let ty = x.ty(&columns);
                            if ty == Type::Mixed {
                                return Err("unsupported mixed COUNT DISTINCT types".into());
                            }
                            distinct.ty = ty;
                            exprs.push(Expr::Literal(Value::BigInt(0)));
                            types.push(Type::BigInt);
                        }
                        Aggregate::List(x, _) => {
                            x.bind(&names, &columns)?;
                            let ty = x.ty(&columns).list();
                            if ty == Type::Mixed {
                                return Err("invalid LIST element type".into());
                            }
                            exprs.push(Expr::Literal(Value::Null));
                            types.push(ty);
                        }
                        Aggregate::Sum(x) => {
                            x.bind(&names, &columns)?;
                            exprs.push(Expr::Literal(Value::Null));
                            types.push(match x.ty(&columns) {
                                Type::Float | Type::Double => Type::Double,
                                Type::Bool | Type::Null => Type::HugeInt,
                                Type::UHugeInt => Type::UHugeInt,
                                Type::Decimal(w, s) => Type::decimal_sum(w, s)?,
                                Type::BigNum => Type::BigNum,
                                ty if ty.integer() => Type::HugeInt,
                                _ => return Err("expected number in SUM".into()),
                            });
                        }
                        Aggregate::Min(x) | Aggregate::Max(x) => {
                            x.bind(&names, &columns)?;
                            exprs.push(Expr::Literal(Value::Null));
                            types.push(x.ty(&columns));
                        }
                    }
                    aggregates.push((exprs.len() - 1, agg));
                }
                Item::Star => {
                    if names.is_empty() {
                        return Err("star requires a source".into());
                    }
                    for (i, (_, n)) in names.iter().enumerate() {
                        out.names.push(n.clone());
                        exprs.push(Expr::Slot(i));
                        types.push(columns[i].clone());
                    }
                }
                Item::Expression(mut x, alias) => {
                    out.names.push(alias.unwrap_or_else(|| match &x {
                        Expr::Column(_, n) => n.clone(),
                        _ => format!("expr{}", exprs.len()),
                    }));
                    x.bind_with_rows(&names, &columns, Some(&rows))?;
                    types.push(x.ty(&columns));
                    exprs.push(x);
                }
            }
        }
        // Keep input sort keys out of the visible schema and positional ORDER BY.
        let mut alias_keys = vec![];
        if group.is_none() && aggregates.is_empty() {
            for key in order {
                if let SortColumn::Field(expr) = &key.column {
                    let mut root = expr.as_ref();
                    while let Expr::StructCall(_, args, _) = root {
                        let Some(first) = args.first() else { break };
                        root = first;
                    }
                    if let Expr::Column(q, name) = root {
                        let base = q.as_ref().unwrap_or(name);
                        if out.names.contains(base)
                            && !names.iter().any(|(table, col)| {
                                col == base || (q.is_some() && table == q && col == name)
                            })
                        {
                            alias_keys.push(key);
                            continue;
                        }
                    }
                }
                let mut expr = match &mut key.column {
                    SortColumn::Field(x) => {
                        std::mem::replace(x.as_mut(), Expr::Literal(Value::Null))
                    }
                    SortColumn::Name(name) if !out.names.contains(name) => {
                        Expr::Column(None, name.clone())
                    }
                    _ => continue,
                };
                expr.bind(&names, &columns)?;
                key.column = SortColumn::Hidden(exprs.len());
                types.push(expr.ty(&columns));
                exprs.push(expr);
            }
        }
        let input_end = exprs.len();
        if !alias_keys.is_empty() {
            let aliases: Vec<_> = out.names.iter().cloned().map(|n| (None, n)).collect();
            for key in alias_keys {
                let SortColumn::Field(mut expr) =
                    std::mem::replace(&mut key.column, SortColumn::Hidden(exprs.len()))
                else {
                    unreachable!()
                };
                expr.bind(&aliases, &types)?;
                types.push(expr.ty(&types));
                exprs.push(*expr);
            }
        }
        let mut budget = super::list::Budget::default();
        // A folded STRUCT literal shares its payload across the entire projection.
        for expr in &exprs {
            if let Expr::Literal(value @ Value::Struct(_)) = expr {
                budget.charge(value)?;
            }
        }
        let mut project = |row: &[Value]| -> Result<super::Row> {
            let mut values = Vec::new();
            values
                .try_reserve_exact(exprs.len())
                .map_err(|_| "not enough memory for projection")?;
            for (i, expr) in exprs.iter().enumerate() {
                let value = expr.eval(if i < input_end { row } else { &values })?;
                if matches!(expr, Expr::Literal(Value::Struct(_))) {
                    budget.charge_shared_slot()?;
                } else if !matches!(expr, Expr::Slot(_))
                    && matches!(value, Value::List(_) | Value::Struct(_))
                {
                    budget.charge(&value)?;
                }
                values.push(value);
            }
            Ok(values)
        };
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
            if filter.is_none()
                && let Some(values) = aggregates
                    .iter()
                    .map(|(_, agg)| agg.reduce(&rows, &columns))
                    .collect::<Option<Vec<_>>>()
            {
                out.rows.push(values);
                return Ok(Table { types, data: out });
            }
            out.rows.push(project(&[])?);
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
            out.rows = match group {
                Some(slot) => group_identity(rows, slot, columns[slot].clone())?,
                None => rows.into_owned(),
            };
            return Ok(Table { types, data: out });
        }
        // Reuse the row buffers for a single computed column on owned inputs.
        if group.is_none()
            && aggregates.is_empty()
            && filter.is_none()
            && exprs.len() == 1
            && columns.len() == 1
            && let Cow::Owned(mut input) = rows
        {
            for row in &mut input {
                row[0] = exprs[0].eval(row)?;
                if matches!(exprs[0], Expr::Literal(Value::Struct(_))) {
                    budget.charge_shared_slot()?;
                } else if !matches!(exprs[0], Expr::Slot(_))
                    && matches!(row[0], Value::List(_) | Value::Struct(_))
                {
                    budget.charge(&row[0])?;
                }
            }
            out.rows = input;
            return Ok(Table { types, data: out });
        }
        let mut groups = HashMap::new();
        let mut consume = |row: &[Value]| -> Result<()> {
            if let Some(x) = &filter
                && !x.matches_filter(row, true)?
            {
                return Ok(());
            }
            let index = if let Some(slot) = group {
                match groups.entry(GroupKey::new(&row[slot], columns[slot].clone())) {
                    Entry::Occupied(e) => *e.get(),
                    Entry::Vacant(e) => {
                        // Widen only the projected key, not filter or aggregate inputs.
                        if columns[slot] == Type::Double && row[slot].ty() != Type::Double {
                            let mut widened = row.to_vec();
                            widened[slot] = row[slot].clone().cast(Type::Double)?;
                            out.rows.push(project(&widened)?);
                        } else {
                            out.rows.push(project(row)?);
                        }
                        *e.insert(out.rows.len() - 1)
                    }
                }
            } else if aggregates.is_empty() {
                out.rows.push(project(row)?);
                return Ok(());
            } else {
                0
            };
            for (i, agg) in &mut aggregates {
                agg.update(&mut out.rows[index][*i], types[*i].clone(), row, index)?;
            }
            Ok(())
        };
        match rows {
            Cow::Borrowed(input) => input.iter().try_for_each(|row| consume(row))?,
            Cow::Owned(input) => input.into_iter().try_for_each(|row| consume(&row))?,
        }
        for (i, agg) in aggregates {
            if matches!(agg, Aggregate::Sum(_)) && matches!(types[i], Type::Decimal(..)) {
                for row in &out.rows {
                    if let Value::Decimal(d) = &row[i]
                        && d.coefficient.magnitude().to_str_radix(10).len() > d.width as usize
                    {
                        return Err(super::Error::Overflow("Overflow in SUM of DECIMAL".into()));
                    }
                }
            }
            if types[i] == Type::Double && (group.is_some() || matches!(agg, Aggregate::Max(_))) {
                for row in &mut out.rows {
                    row[i] = row[i].clone().cast(Type::Double)?;
                }
            }
        }
        Ok(Table { types, data: out })
    }
}

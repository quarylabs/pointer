mod blob;
mod conditional;
use conditional::Case;
mod like;
mod numeric;
mod prepared;
mod query;
mod random;
mod regexp;
mod threads;
mod transaction;
mod value;
mod variables;
use query::{StoredTable, membership};
use sqlparser::tokenizer::Token;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};
use transaction::{Command, Transaction};
use value::Type;
pub use value::Value;

type Result<T> = std::result::Result<T, String>;
pub type Row = Vec<Value>;

#[derive(Debug, Clone, Default)]
pub struct Output {
    pub names: Vec<String>,
    pub rows: Vec<Row>,
}

#[derive(Default)]
pub struct Session {
    global_integer_division: Arc<Mutex<variables::DivisionMode>>,
    integer_division: Option<variables::DivisionMode>,
    random: random::Connection,
    default_null_order: query::NullOrder,
    temporary_owner: bool,
    variables: HashMap<String, (Type, Value)>,
    prepared: HashMap<String, prepared::Template>,
    committed: Arc<Mutex<Catalog>>,
    transaction: Option<Transaction>,
}

type CsvReader = dyn Fn(&str) -> std::result::Result<String, String> + Send + Sync;

impl Session {
    /// Install a host-supplied data source. SQL itself has no filesystem access.
    pub fn with_csv_reader(
        reader: impl Fn(&str) -> std::result::Result<String, String> + Send + Sync + 'static,
    ) -> Self {
        let catalog = Catalog {
            csv: Some(Arc::new(reader)),
            ..Catalog::default()
        };
        Self {
            committed: Arc::new(Mutex::new(catalog)),
            ..Self::default()
        }
    }
}

#[derive(Clone, Default)]
struct Catalog {
    csv: Option<Arc<CsvReader>>,
    checkpoint: Option<Arc<Mutex<std::fs::File>>>,
    schema_only: bool,
    threads: Arc<threads::Threads>,
    tables: HashMap<String, Arc<StoredTable>>,
}

#[derive(Default)]
struct Parser {
    random: random::Connection,
    bind_error: Option<&'static str>,
    inputs: Vec<membership::Input>,
    query_depth: u8,
    expanded_tokens: usize,
    outer_depth: u8,
    current_null_order: Option<Arc<OnceLock<query::NullOrder>>>,
    lookups: variables::Lookups,
    prepared_division: Option<bool>,
    qualify_windows: Option<Vec<query::Window>>,
    parameters: Option<prepared::Parameters>,
    current_threads: Option<Arc<OnceLock<i32>>>,
    tokens: std::vec::IntoIter<Token>,
}
impl Parser {
    fn peek(&self) -> &Token {
        self.tokens.as_slice().first().unwrap_or(&Token::EOF)
    }
    fn eat(&mut self, t: Token) -> bool {
        if self.peek() == &t {
            self.tokens.next();
            true
        } else {
            false
        }
    }
    fn at_keyword(&self, offset: usize, k: &str) -> bool {
        matches!(self.tokens.as_slice().get(offset), Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(k))
    }
    fn keyword(&mut self, k: &str) -> bool {
        if self.at_keyword(0, k) {
            self.tokens.next();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, t: Token) -> Result<()> {
        if self.eat(t.clone()) {
            Ok(())
        } else {
            Err(format!("expected {t}, got {}", self.peek()))
        }
    }
    fn ty(&mut self) -> Result<Type> {
        match self.tokens.next() {
            Some(Token::Word(w))
                if w.value.eq_ignore_ascii_case("float") && self.eat(Token::LParen) =>
            {
                let Some(Token::Number(bits, false)) = self.tokens.next() else {
                    return Err("expected integer FLOAT precision".into());
                };
                self.expect(Token::RParen)?;
                match bits.parse::<u64>() {
                    Ok(0) => Err("precision for type float must be at least 1 bit".into()),
                    Ok(1..=24) => Ok(Type::Float),
                    Ok(25..=53) => Ok(Type::Double),
                    Ok(_) => Err("precision for type float must be less than 54 bits".into()),
                    Err(_) => Err("expected integer FLOAT precision".into()),
                }
            }
            Some(Token::Word(w)) => Type::parse(&w.value),
            _ => Err("expected type".into()),
        }
    }
    fn expr(&mut self, min: u8, depth: u8) -> Result<Expr> {
        if depth + self.outer_depth > 64 {
            return Err("expression depth limit".into());
        }
        let mut left = if let Some(slot) = self.qualify_window()? {
            Expr::Slot(slot)
        } else if self.keyword("not") {
            Expr::Not(Box::new(self.expr(3, depth + 1)?))
        } else if self.function("exists") {
            self.scalar_input(depth, true)?
        } else if self.peek() == &Token::LParen && self.starts_query(1) {
            self.tokens.next();
            self.scalar_input(depth, false)?
        } else if self.eat(Token::LParen) {
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            x
        } else if self.eat(Token::Minus) {
            // Include the sign when sizing a literal, but postfix casts bind first.
            if let [Token::Number(n, false), rest @ ..] = self.tokens.as_slice()
                && !matches!(rest.first(), Some(Token::DoubleColon))
            {
                let value = Value::number(&format!("-{n}"))?;
                self.tokens.next();
                Expr::Literal(value)
            } else {
                Expr::Neg(Box::new(self.expr(8, depth + 1)?))
            }
        } else if self.keyword("case") {
            self.case_expr(depth + 1)?
        } else if matches!(self.tokens.as_slice().get(1), Some(Token::LParen))
            && let Token::Word(w) = self.peek()
            && match w.value.to_ascii_lowercase().as_str() {
                "if" | "ifnull" | "nullif" => true,
                "coalesce" => w.quote_style.is_none(),
                _ => false,
            }
        {
            self.conditional_call(depth + 1)?
        } else if self.function("getvariable") {
            // Resolve names before rows exist, never against QUALIFY window slots.
            let windows = self.qualify_windows.take();
            let name = self.expr(0, depth + 1)?;
            if name.is_volatile() {
                return Err("getvariable requires a constant VARCHAR name".into());
            }
            self.qualify_windows = windows;
            self.expect(Token::RParen)?;
            self.lookup(name, false)
        } else if let Some(expr) = self.like_function(depth)? {
            expr
        } else if let Some(call) = self.regexp(depth)? {
            call
        } else if self.function("current_setting") {
            let Some(Token::SingleQuotedString(name)) = self.tokens.next() else {
                return Err("expected setting name".into());
            };
            self.expect(Token::RParen)?;
            if name.eq_ignore_ascii_case("integer_division") {
                Expr::Variable(self.lookups.division_slot())
            } else {
                threads::check_name(&name)?;
                Expr::Threads(self.current_threads.get_or_insert_default().clone())
            }
        } else if self.function("fdiv") {
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::Comma)?;
            let y = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::Floor(Box::new(Expr::Binary(Box::new(x), Token::Div, Box::new(y))))
        } else if self.function("concat") {
            let mut args = vec![self.expr(0, depth + 1)?];
            while self.eat(Token::Comma) {
                args.push(self.expr(0, depth + 1)?);
            }
            self.expect(Token::RParen)?;
            Expr::Concat(args)
        } else if self.function("octet_length") {
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::OctetLength(Box::new(x))
        } else if self.function("typeof") {
            let x = self.branch(depth + 1, true)?;
            self.expect(Token::RParen)?;
            Expr::TypeOf(Box::new(x))
        } else if matches!(
            self.tokens.as_slice().get(1),
            Some(Token::SingleQuotedString(_))
        ) && (self.at_keyword(0, "blob")
            || self.at_keyword(0, "bytea")
            || self.at_keyword(0, "uuid"))
        {
            let ty = self.ty()?;
            let Some(Token::SingleQuotedString(s)) = self.tokens.next() else {
                unreachable!()
            };
            Expr::Cast(Box::new(Expr::Literal(Value::Text(s))), ty)
        } else if self.function("random") {
            self.expect(Token::RParen)?;
            Expr::Random(Arc::new(random::Stream::new(self.random.clone())))
        } else if self.function("setseed") {
            let seed = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::SetSeed(self.random.clone(), Box::new(seed))
        } else if self.function("abs") {
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::Abs(Box::new(x))
        } else if (self.at_keyword(0, "cast") || self.at_keyword(0, "try_cast"))
            && matches!(self.tokens.as_slice().get(1), Some(Token::LParen))
        {
            let tolerant = self.at_keyword(0, "try_cast");
            self.tokens.next();
            self.expect(Token::LParen)?;
            let x = self.expr(0, depth + 1)?;
            if !self.keyword("as") {
                return Err("expected AS".into());
            }
            let ty = self.ty()?;
            self.expect(Token::RParen)?;
            if tolerant {
                Expr::TryCast(Box::new(x), ty)
            } else {
                Expr::Cast(Box::new(x), ty)
            }
        } else if self.keyword("true") {
            Expr::Literal(Value::Bool(true))
        } else if self.keyword("false") {
            Expr::Literal(Value::Bool(false))
        } else if self.keyword("null") {
            Expr::Literal(Value::Null)
        } else {
            match self.tokens.next() {
                Some(Token::Placeholder(key)) => self.placeholder(&key)?,
                Some(Token::Number(n, false)) => Expr::Literal(Value::number(&n)?),
                Some(Token::SingleQuotedString(s)) => Expr::Literal(Value::Text(s)),
                Some(Token::Word(w)) => {
                    let name = w.value.to_ascii_lowercase();
                    if self.eat(Token::Period) {
                        Expr::Column(Some(name), self.ident()?)
                    } else {
                        Expr::Column(None, name)
                    }
                }
                t => return Err(format!("unsupported expression {t:?}")),
            }
        };
        let mut chain = 0;
        // LIKE, BETWEEN and IS NULL close the predicate even across casts.
        // Parentheses and comparison RHSs get a fresh expr call.
        let mut predicate_ended = false;
        loop {
            if self.eat(Token::DoubleColon) {
                left = Expr::Cast(Box::new(left), self.ty()?);
            } else if min <= 1 && self.keyword("or") {
                left = Expr::Or(Box::new(left), Box::new(self.expr(2, depth + 1)?));
            } else if min <= 2 && self.keyword("and") {
                left = Expr::And(Box::new(left), Box::new(self.expr(3, depth + 1)?));
            } else if min <= 4
                && (self.at_keyword(0, "in")
                    || self.at_keyword(0, "not") && self.at_keyword(1, "in"))
            {
                if predicate_ended {
                    return Err("Parser Error: syntax error at or near \"IN\"".into());
                }
                left = self.membership(left, depth)?;
            } else if min <= 4
                && let Some(op) = self.like_operator()?
            {
                if predicate_ended {
                    return Err(format!("Parser Error: unexpected {}", op.sql_operator()));
                }
                predicate_ended = true;
                let mut args = vec![left, self.expr(5, depth + 1)?];
                if self.keyword("escape") {
                    args.push(self.expr(5, depth + 1)?);
                }
                left = Expr::Like(op, args);
            } else if min <= 4
                && (self.at_keyword(0, "between")
                    || self.at_keyword(0, "not") && self.at_keyword(1, "between"))
            {
                if predicate_ended {
                    return Err("Parser Error: unexpected BETWEEN".into());
                }
                predicate_ended = true;
                let negated = self.keyword("not");
                self.require("between")?;
                self.keyword("asymmetric");
                let lower = self.expr(5, depth + 1)?;
                self.require("and")?;
                let upper = self.expr(5, depth + 1)?;
                left = Expr::Between(Box::new([left, lower, upper]));
                if negated {
                    left = Expr::Not(Box::new(left));
                }
            } else if min <= 3 && self.keyword("is") {
                predicate_ended = true;
                let negated = self.keyword("not");
                self.require("null")?;
                left = Expr::IsNull(Box::new(left), negated);
            } else {
                let prec = match self.peek() {
                    Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq => 3,
                    Token::StringConcat => 5,
                    Token::Plus | Token::Minus => 6,
                    Token::Mul | Token::Div | Token::DuckIntDiv | Token::Mod => 7,
                    _ => break,
                };
                if prec < min {
                    break;
                }
                let op = self.tokens.next().unwrap();
                let right = self.expr(prec + 1, depth + 1)?;
                left = match (op, self.prepared_division) {
                    (Token::Div, None) => Expr::Slash(
                        Box::new(left),
                        self.lookups.division_slot(),
                        Box::new(right),
                    ),
                    (Token::Div, Some(true)) => {
                        Expr::Binary(Box::new(left), Token::DuckIntDiv, Box::new(right))
                    }
                    (op, _) => Expr::Binary(Box::new(left), op, Box::new(right)),
                };
            }
            chain += 1;
            if chain > 64 {
                return Err("expression length limit".into());
            }
        }
        Ok(left)
    }
}
#[derive(Clone)]
struct Binding {
    table: Option<String>,
    name: String,
    slot: usize,
    constant_null: bool,
    // USING keeps the qualified slot, but redirects or hides the bare name and *.
    visible: Option<usize>,
}

impl Binding {
    fn new(table: Option<String>, name: String, slot: usize) -> Self {
        Self {
            table,
            name,
            slot,
            visible: Some(slot),
            constant_null: false,
        }
    }

    fn offset(mut self, width: usize) -> Self {
        self.slot += width;
        self.visible = self.visible.map(|slot| slot + width);
        self
    }

    fn lookup(
        names: &[Self],
        qualifier: &Option<String>,
        name: &str,
    ) -> Result<Option<(usize, usize)>> {
        let mut matches = names
            .iter()
            .enumerate()
            .filter(|(_, b)| b.name == name)
            .filter_map(|(i, b)| b.resolve(qualifier).map(|slot| (i, slot)));
        let found = matches.next();
        if matches.next().is_some() {
            return Err(format!("ambiguous column {name}"));
        }
        Ok(found)
    }

    fn using_key(names: &[Self], name: &str) -> Result<(usize, usize)> {
        Self::lookup(names, &None, name)?.ok_or_else(|| format!("unknown column {name}"))
    }

    fn resolve(&self, qualifier: &Option<String>) -> Option<usize> {
        if qualifier.is_none() {
            self.visible
        } else if qualifier == &self.table {
            Some(self.slot)
        } else {
            None
        }
    }
}

#[derive(Clone)]
enum Expr {
    TypeOf(Box<Expr>),
    // Skip evaluation but retain the bound operand for GROUP BY validation.
    FoldedNull(Box<Expr>),
    OctetLength(Box<Expr>),
    Random(Arc<random::Stream>),
    SetSeed(random::Connection, Box<Expr>),
    Case(Box<Case>),
    Coalesce(Vec<Expr>, Type),
    NullIf(Box<Expr>, Box<Expr>),
    Like(like::Like, Vec<Expr>),
    Parameter(prepared::Slot),
    Variable(prepared::Slot),
    Threads(Arc<OnceLock<i32>>),
    Column(Option<String>, String),
    Slot(usize),
    IsNull(Box<Expr>, bool),

    Literal(Value),
    Neg(Box<Expr>),
    Regex(Box<regexp::Call>),
    Abs(Box<Expr>),
    Floor(Box<Expr>),
    Concat(Vec<Expr>),
    Cast(Box<Expr>, Type),
    TryCast(Box<Expr>, Type),
    Slash(Box<Expr>, prepared::Slot, Box<Expr>),
    Binary(Box<Expr>, Token, Box<Expr>),
    In(Box<membership::Predicate>),
    Scalar(membership::Scalar),
    Between(Box<[Expr; 3]>),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}
// A lone integer literal can still adopt a narrow type. Two literals
// together resolve to their ordinary integer type.
#[derive(Clone, Copy)]
enum InferredType {
    Typed(Type),
    Literal(i32),
}

impl InferredType {
    fn of(expr: &Expr, columns: &[Type]) -> Self {
        match expr {
            Expr::Literal(Value::Int(n)) => Self::Literal(*n),
            _ => Self::Typed(expr.ty(columns)),
        }
    }

    fn combine(self, next: Self) -> Self {
        match (self, next) {
            (Self::Literal(n), Self::Typed(t)) | (Self::Typed(t), Self::Literal(n))
                if matches!(t, Type::TinyInt | Type::SmallInt) && Value::Int(n).cast(t).is_ok() =>
            {
                Self::Typed(t)
            }
            _ => Self::Typed(self.resolve().common(next.resolve())),
        }
    }

    fn resolve(self) -> Type {
        match self {
            Self::Typed(t) => t,
            Self::Literal(_) => Type::Int,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Dependency {
    Constant,
    Group(Option<usize>),
}

impl Expr {
    fn cast_to(&mut self, ty: Type) {
        let operand = std::mem::replace(self, Self::Literal(Value::Null));
        *self = Self::Cast(Box::new(operand), ty);
    }

    fn check_ordering(&self, columns: &[Type], target: Type) -> Result<()> {
        match self.ty(columns) {
            Type::Text if !matches!(self, Self::Literal(Value::Text(_))) => {
                let name = target.sql_name()?;
                Err(format!(
                    "{name} ordering requires an explicit VARCHAR cast to {name}"
                ))
            }
            Type::Blob if target == Type::Uuid => {
                Err("ordering UUID and BLOB requires an explicit cast".into())
            }
            _ => Ok(()),
        }
    }

    fn constant_null(&self, names: &[Binding], offset: usize) -> bool {
        match self {
            Self::Literal(Value::Null) | Self::FoldedNull(_) => true,
            Self::Cast(x, _) | Self::TryCast(x, _) => x.constant_null(names, offset),
            Self::Coalesce(args, _) => args.iter().all(|x| x.constant_null(names, offset)),
            Self::Slot(i) => names
                .iter()
                .any(|b| b.slot + offset == *i && b.constant_null),
            _ => false,
        }
    }

    // A simple CASE shares its left operand, so request its cast per test.
    fn bind_comparison(
        &self,
        op: &Token,
        other: &mut Self,
        columns: &[Type],
        names: &[Binding],
        offset: usize,
    ) -> Result<bool> {
        let ordering = matches!(op, Token::Lt | Token::LtEq | Token::Gt | Token::GtEq);
        if !ordering && !matches!(op, Token::Eq | Token::Neq) {
            return Ok(false);
        }
        match (self.ty(columns), other.ty(columns)) {
            (Type::Uuid, _) if ordering => other.check_ordering(columns, Type::Uuid)?,
            (_, Type::Uuid) if ordering => self.check_ordering(columns, Type::Uuid)?,
            (Type::Blob, ty @ (Type::Text | Type::Blob)) => {
                if ordering {
                    other.check_ordering(columns, Type::Blob)?;
                }
                if self.constant_null(names, offset) {
                    let bound = std::mem::replace(other, Self::Literal(Value::Null));
                    *other = Self::FoldedNull(Box::new(bound));
                } else if ty == Type::Text {
                    other.cast_to(Type::Blob);
                }
            }
            (Type::Text, Type::Blob) => {
                if ordering {
                    self.check_ordering(columns, Type::Blob)?;
                }
                // DuckDB folds a literal on the left before a NULL on the right.
                return Ok(self.literal_expression() || !other.constant_null(names, offset));
            }
            _ => {}
        }
        Ok(false)
    }

    fn widened_negation(value: &Value) -> Option<Type> {
        match value {
            Value::TinyInt(i8::MIN) => Some(Type::SmallInt),
            Value::SmallInt(i16::MIN) => Some(Type::Int),
            Value::Int(i32::MIN) => Some(Type::BigInt),
            Value::BigInt(i64::MIN) => Some(Type::HugeInt),
            _ => None,
        }
    }

    fn depends_only_on(&self, slot: Dependency) -> bool {
        self.all_nodes(&|node| match node {
            Self::FoldedNull(x) => x.depends_only_on(slot),
            Self::Slot(i) => slot == Dependency::Group(Some(*i)),
            // Scalars are independent of the group key but not foldable constants.
            Self::Scalar(_) => matches!(slot, Dependency::Group(_)),
            Self::Column(..) => false,
            _ => true,
        })
    }

    fn is_foldable(&self) -> bool {
        self.depends_only_on(Dependency::Constant) && !self.is_volatile()
    }

    fn references_alias(&self, alias: &str) -> bool {
        !self.all_nodes(&|expr| {
            !matches!(expr, Self::Column(table, name)
                if table.as_deref().is_none_or(|t| t == "alias")
                    && name.eq_ignore_ascii_case(alias))
        })
    }

    fn is_volatile(&self) -> bool {
        !self.all_nodes(&|node| !matches!(node, Self::Random(_) | Self::SetSeed(..)))
    }

    fn all_nodes(&self, check: &impl Fn(&Expr) -> bool) -> bool {
        if !check(self) {
            return false;
        }
        match self {
            Self::Case(case) => case.all_nodes(check),
            Self::Coalesce(args, _) => args.iter().all(|x| x.all_nodes(check)),
            Self::Concat(args) | Self::Like(_, args) => args.iter().all(|arg| arg.all_nodes(check)),
            Self::Regex(call) => call.args.iter().all(|arg| arg.all_nodes(check)),
            Self::Variable(_) | Self::Parameter(_) | Self::Literal(_) | Self::Threads(_) => true,
            Self::Column(..) | Self::Slot(_) | Self::Random(_) | Self::Scalar(_) => true,
            Self::TypeOf(_) | Self::FoldedNull(_) => true,
            Self::OctetLength(x) | Self::SetSeed(_, x) => x.all_nodes(check),
            Self::Floor(x)
            | Self::Not(x)
            | Self::IsNull(x, _)
            | Self::Neg(x)
            | Self::Abs(x)
            | Self::Cast(x, _)
            | Self::TryCast(x, _) => x.all_nodes(check),
            Self::In(p) => p.all_nodes(check),
            Self::Between(args) => args.iter().all(|x| x.all_nodes(check)),
            Self::Slash(l, _, r)
            | Self::Binary(l, _, r)
            | Self::And(l, r)
            | Self::Or(l, r)
            | Self::NullIf(l, r) => l.all_nodes(check) && r.all_nodes(check),
        }
    }
    fn bind(&mut self, names: &[Binding], columns: &[Type]) -> Result<()> {
        self.bind_scope(names, &mut [], 0, columns.len(), columns)?;
        self.initialize_random();
        Ok(())
    }

    fn initialize_random(&self) {
        self.all_nodes(&|node| {
            if let Self::Random(stream) = node {
                stream.initialize();
            }
            true
        });
    }
    fn bind_scope(
        &mut self,
        names: &[Binding],
        aliases: &mut [query::SelectAlias],
        offset: usize,
        input_width: usize,
        columns: &[Type],
    ) -> Result<()> {
        if let Self::Slash(_, mode, _) = self {
            let op = match mode.get() {
                Some((_, Value::Bool(true))) => Token::DuckIntDiv,
                Some((_, Value::Bool(false) | Value::Null)) => Token::Div,
                _ => return Err("unresolved division mode".into()),
            };
            let Self::Slash(l, _, r) = std::mem::replace(self, Self::Literal(Value::Null)) else {
                unreachable!()
            };
            *self = Self::Binary(l, op, r);
        }
        match self {
            Self::TypeOf(x) => {
                // Type-only references must not schedule QUALIFY alias evaluation.
                x.bind_scope(names, &mut aliases.to_vec(), offset, input_width, columns)?;
                *self = Self::Literal(Value::Text(x.ty(columns).sql_name()?));
            }
            Self::OctetLength(x) => {
                x.bind_scope(names, aliases, offset, input_width, columns)?;
                if x.ty(columns) != Type::Blob {
                    return Err("octet_length expects a BLOB".into());
                }
            }
            Self::SetSeed(_, seed) => {
                seed.bind_scope(names, aliases, offset, input_width, columns)?;
                let ty = seed.ty(columns);
                if !(ty.integer()
                    || matches!(ty, Type::Null | Type::Double | Type::Float)
                    || matches!(**seed, Self::Literal(Value::Text(_))))
                {
                    return Err("setseed expects a DOUBLE".into());
                }
            }
            Self::Scalar(cell) if cell.lock().unwrap().is_none() => {
                return Err("unresolved scalar subquery".into());
            }
            Self::In(p) => p.bind(
                |x| x.bind_scope(names, aliases, offset, input_width, columns),
                columns,
            )?,
            Self::Case(case) => case.bind(
                |x| x.bind_scope(names, aliases, offset, input_width, columns),
                columns,
                names,
                offset,
            )?,
            Self::Coalesce(args, ty) => {
                for arg in args.iter_mut() {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                *ty = conditional::result_type(args.iter(), columns)?;
            }
            Self::Regex(call) => {
                for arg in &mut call.args {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                call.bind_pattern()?;
            }
            Self::Column(qualifier, name) => {
                let slot = if let Some((_, i)) = Binding::lookup(names, qualifier, name)? {
                    i
                } else if qualifier.as_deref().is_none_or(|q| q == "alias") {
                    let mut matches = aliases.iter_mut().filter(|a| a.name == *name);
                    let alias = matches
                        .next()
                        .ok_or_else(|| format!("unknown column {name}"))?;
                    if matches.next().is_some() {
                        return Err(format!("ambiguous alias {name}"));
                    }
                    if alias.volatile {
                        return Err(format!("alias {name} has side effects"));
                    }
                    alias.used = true;
                    input_width + alias.slot
                } else {
                    return Err(format!("unknown column {name}"));
                };
                *self = Self::Slot(offset + slot);
            }
            Self::Concat(args) | Self::Like(_, args) => {
                for arg in args.iter_mut() {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                if let Self::Like(op, args) = self
                    && args.iter().any(|arg| {
                        !matches!(arg.ty(columns), Type::Text | Type::Null | Type::Mixed)
                    })
                {
                    return Err(format!(
                        "Binder Error: {} expects VARCHAR operands",
                        op.sql_operator()
                    ));
                }
            }
            Self::Neg(x) => {
                x.bind_scope(names, aliases, offset, input_width, columns)?;
                // Only a constant minimum can change the result width at bind time.
                if x.is_foldable()
                    && let Ok(value) = x.eval(&[])
                    && let Some(wider) = Self::widened_negation(&value)
                {
                    **x = Self::Literal(value.cast(wider)?);
                }
            }
            Self::Cast(x, ty) => {
                x.bind_scope(names, aliases, offset, input_width, columns)?;
                // Keep explicit INT casts distinct from untyped integer literals.
                if ty.integer()
                    && *ty != Type::Int
                    && let Self::Literal(v) = x.as_ref()
                    && v.ty().integer()
                    && let Ok(value) = v.clone().cast(*ty)
                {
                    *self = Self::Literal(value);
                }
            }
            Self::Not(x)
            | Self::IsNull(x, _)
            | Self::Abs(x)
            | Self::Floor(x)
            | Self::TryCast(x, _) => x.bind_scope(names, aliases, offset, input_width, columns)?,
            Self::Between(args) => {
                for x in args.iter_mut() {
                    x.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                if let Some(target) = [Type::Uuid, Type::Blob]
                    .into_iter()
                    .find(|t| args.iter().any(|x| x.ty(columns) == *t))
                {
                    // BETWEEN resolves the input and lower bound before the upper bound.
                    if args[0].ty(columns).common(args[1].ty(columns)) == Type::Text {
                        return Err("incompatible BETWEEN types".into());
                    }
                    let null_input = args[0].constant_null(names, offset);
                    for x in args.iter_mut() {
                        x.check_ordering(columns, target)?;
                        if !null_input && x.ty(columns) == Type::Text {
                            x.cast_to(target);
                        }
                    }
                }
            }
            Self::Binary(l, op, r) => {
                l.bind_scope(names, aliases, offset, input_width, columns)?;
                r.bind_scope(names, aliases, offset, input_width, columns)?;
                if l.bind_comparison(op, r, columns, names, offset)? {
                    l.cast_to(Type::Blob);
                }
                if matches!(
                    op,
                    Token::Eq | Token::Neq | Token::Lt | Token::LtEq | Token::Gt | Token::GtEq
                ) {
                    let equality = matches!(op, Token::Eq | Token::Neq);
                    let types = (l.ty(columns), r.ty(columns));
                    let null_uuid = (types.0 == Type::Uuid
                        && (l.constant_null(names, offset)
                            || (l.is_foldable() && matches!(l.eval(&[]), Ok(Value::Null)))))
                        || (types.1 == Type::Uuid
                            && !l.is_foldable()
                            && (r.constant_null(names, offset)
                                || (r.is_foldable() && matches!(r.eval(&[]), Ok(Value::Null)))));
                    match types {
                        // DuckDB folds constants left to right. A constant UUID can
                        // become bytes unless a constant BLOB was visited first.
                        (Type::Uuid, Type::Blob) if equality && l.is_foldable() => {
                            l.cast_to(Type::Blob)
                        }
                        (Type::Blob, Type::Uuid)
                            if equality && !l.is_foldable() && r.is_foldable() =>
                        {
                            r.cast_to(Type::Blob)
                        }
                        (Type::Uuid, Type::Text | Type::Blob) => r.cast_to(Type::Uuid),
                        (Type::Text | Type::Blob, Type::Uuid) => l.cast_to(Type::Uuid),
                        _ => {}
                    }
                    if null_uuid {
                        let comparison = std::mem::replace(self, Self::Literal(Value::Null));
                        *self = Self::FoldedNull(Box::new(comparison));
                    }
                } else if matches!(
                    op,
                    Token::Plus | Token::Minus | Token::Mul | Token::Mod | Token::DuckIntDiv
                ) {
                    // A fitting integer literal takes the other operand's narrow width.
                    l.bind_integer_literal(r, columns);
                    r.bind_integer_literal(l, columns);
                }
            }
            Self::And(l, r) | Self::Or(l, r) | Self::NullIf(l, r) => {
                l.bind_scope(names, aliases, offset, input_width, columns)?;
                r.bind_scope(names, aliases, offset, input_width, columns)?;
            }
            _ => {}
        }
        // A DOUBLE derived column can still contain integer rows.
        if let Self::Binary(l, Token::Mod, r) = self {
            for operand in [l, r] {
                if operand.ty(columns) == Type::Double {
                    let inner = std::mem::replace(operand.as_mut(), Self::Literal(Value::Null));
                    **operand = Self::Cast(Box::new(inner), Type::Double);
                }
            }
        }
        Ok(())
    }
    fn bind_integer_literal(&mut self, other: &Self, columns: &[Type]) {
        if let Self::Literal(Value::Int(n)) = self
            && let ty @ (Type::TinyInt | Type::SmallInt) = other.ty(columns)
            && let Ok(value) = Value::Int(*n).cast(ty)
        {
            *self = Self::Literal(value);
        }
    }
    fn ty(&self, columns: &[Type]) -> Type {
        match self {
            Self::Slash(..) | Self::Column(..) => unreachable!("unbound expression"),
            Self::Case(case) => case.ty,
            Self::FoldedNull(x) => x.ty(columns),
            Self::Coalesce(_, ty) => *ty,
            Self::NullIf(x, _) => x.ty(columns),
            Self::Slot(i) => columns[*i],
            Self::Variable(slot) | Self::Parameter(slot) => slot.get().expect("parameter bound").0,
            Self::Literal(v) => v.ty(),
            Self::Threads(_) => Type::Int,
            Self::OctetLength(_) => Type::BigInt,
            Self::Concat(_) | Self::TypeOf(_) => Type::Text,
            Self::Random(_) => Type::Double,
            Self::SetSeed(..) => Type::Null,
            Self::Scalar(cell) => {
                cell.lock()
                    .unwrap()
                    .as_ref()
                    .expect("materialized subquery")
                    .0
            }
            Self::In(_) | Self::Like(..) => Type::Bool,
            Self::Between(_) | Self::Not(_) | Self::IsNull(..) | Self::And(..) | Self::Or(..) => {
                Type::Bool
            }
            Self::Cast(_, t) | Self::TryCast(_, t) => *t,
            Self::Regex(call) => call.ty(),
            Self::Floor(x) => x.ty(columns),
            Self::Neg(x) | Self::Abs(x) => x.ty(columns),
            Self::Binary(l, op, r) => Self::binary_type(l.ty(columns), op, r.ty(columns)),
        }
    }
    fn binary_type(left: Type, op: &Token, right: Type) -> Type {
        match op {
            Token::StringConcat => match (left, right) {
                (Type::Blob, Type::Blob) => Type::Blob,
                (Type::Null, _) | (_, Type::Null) => Type::Null,
                (Type::MixedWithBlob, Type::MixedWithBlob | Type::Blob)
                | (Type::Blob, Type::MixedWithBlob) => Type::MixedWithBlob,
                _ => Type::Text,
            },
            Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq => {
                Type::Bool
            }
            _ => match (left, right) {
                (Type::Float, Type::Float) => Type::Float,
                (Type::Float, t) | (t, Type::Float) if *op == Token::Mod && t.integer() => {
                    Type::Float
                }
                _ if *op == Token::Div => Type::Double,
                (a, b) if a.integer() && b.integer() => a.common(b),
                (Type::Null, t) | (t, Type::Null) => t,
                (a, b) if a.is_mixed() || b.is_mixed() => Type::Mixed,
                _ => Type::Double,
            },
        }
    }
    fn integer_equality(&self) -> Option<(usize, i32)> {
        if let Self::Binary(l, Token::Eq, r) = self
            && let (Self::Slot(i), Self::Literal(Value::Int(key)))
            | (Self::Literal(Value::Int(key)), Self::Slot(i)) = (&**l, &**r)
        {
            Some((*i, *key))
        } else {
            None
        }
    }
    // A comparison or formatting operation needs only the integer, not a
    // materialized Value for every intermediate expression. Only BIGINT
    // arithmetic can use this width; narrower results must check their own
    // bounds. Leave errors and NULLs to the normal typed evaluator.
    fn bigint(&self, row: &[Value]) -> Option<i64> {
        match self {
            Self::Slot(i) => match row[*i] {
                Value::BigInt(n) => Some(n),
                _ => None,
            },
            Self::Literal(Value::BigInt(n)) => Some(*n),
            Self::Binary(left, op, right) => {
                let a = left.bigint(row)?;
                let b = right.integer_operand(row)?;
                match op {
                    Token::Plus => a.checked_add(b),
                    Token::Minus => a.checked_sub(b),
                    Token::Mul => a.checked_mul(b),
                    Token::Mod if b != 0 => Some(a.wrapping_rem(b)),
                    Token::DuckIntDiv => a.checked_div(b),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn integer_operand(&self, row: &[Value]) -> Option<i64> {
        match self {
            Self::Literal(Value::Int(n)) => Some(i64::from(*n)),
            Self::Slot(i) => match row[*i] {
                Value::Int(n) => Some(i64::from(n)),
                Value::BigInt(n) => Some(n),
                _ => None,
            },
            _ => self.bigint(row),
        }
    }

    fn matches_filter(&self, row: &[Value], allow_numeric: bool) -> Result<bool> {
        if let Self::In(p) = self {
            return Ok(p.eval(row, true)? == Value::Bool(true));
        }
        if let Some((slot, key)) = self.integer_equality()
            && let Value::Int(value) = row[slot]
        {
            return Ok(value == key);
        }
        if let Self::Or(l, r) = self {
            return Ok(
                l.matches_filter(row, allow_numeric)? || r.matches_filter(row, allow_numeric)?
            );
        }
        if let Self::And(l, r) = self {
            return Ok(
                l.matches_filter(row, allow_numeric)? && r.matches_filter(row, allow_numeric)?
            );
        }
        if let Self::Binary(left, op, right) = self
            && let Some(a) = left.integer_operand(row)
            && let Some(b) = right.integer_operand(row)
        {
            match op {
                Token::Eq => return Ok(a == b),
                Token::Neq => return Ok(a != b),
                Token::Lt => return Ok(a < b),
                Token::LtEq => return Ok(a <= b),
                Token::Gt => return Ok(a > b),
                Token::GtEq => return Ok(a >= b),
                _ => {}
            }
        }
        match self.eval(row)? {
            Value::Bool(b) => Ok(b),
            Value::Null => Ok(false),
            v if allow_numeric => Ok(v.real().map_err(|_| "expected boolean filter")? != 0.0),
            _ => Err("expected boolean filter".into()),
        }
    }
    fn eval_constant(&mut self) -> Result<Value> {
        self.bind(&[], &[])?;
        self.eval(&[])
    }
    fn eval(&self, row: &[Value]) -> Result<Value> {
        match self {
            Self::TypeOf(_) => Err("expression requires binding".into()),
            Self::FoldedNull(_) => Ok(Value::Null),
            Self::OctetLength(x) => match x.eval(row)? {
                Value::Null => Ok(Value::Null),
                Value::Blob(bytes) => Ok(Value::BigInt(
                    bytes.len().try_into().map_err(|_| "integer overflow")?,
                )),
                _ => Err("octet_length expects a BLOB".into()),
            },
            Self::Concat(args) => {
                use std::fmt::Write;
                let mut text = String::with_capacity(24);
                for arg in args {
                    let value = match arg {
                        Self::Literal(v) => v,
                        Self::Slot(i) => &row[*i],
                        _ => {
                            if let Some(n) = arg.bigint(row) {
                                write!(text, "{n}").unwrap();
                                continue;
                            }
                            &arg.eval(row)?
                        }
                    };
                    match value {
                        Value::Null => {}
                        Value::Text(s) => text.push_str(s),
                        v => write!(text, "{v}").unwrap(),
                    }
                }
                Ok(Value::Text(text))
            }
            Self::Case(case) => case.eval(row),
            Self::Coalesce(args, ty) => {
                for arg in args {
                    let value = arg.eval(row)?;
                    if value != Value::Null {
                        return value.cast(*ty);
                    }
                }
                Ok(Value::Null)
            }
            Self::NullIf(x, y) => {
                let value = x.eval(row)?;
                let other = y.eval(row)?;
                if value != Value::Null
                    && other != Value::Null
                    && value.compare_sql(&other)?.is_eq()
                {
                    Ok(Value::Null)
                } else {
                    Ok(value)
                }
            }
            Self::Slot(i) => Ok(row[*i].clone()),
            Self::Column(_, name) => Err(format!("unbound column {name}")),
            Self::In(p) => p.eval(row, false),
            Self::Scalar(cell) => Ok(cell
                .lock()
                .unwrap()
                .as_ref()
                .ok_or("unresolved scalar subquery")?
                .1
                .clone()),
            Self::Like(op, args) => op.eval(args, row),
            Self::IsNull(x, negated) => Ok(Value::Bool((x.eval(row)? == Value::Null) != *negated)),
            Self::Variable(slot) | Self::Parameter(slot) => {
                Ok(slot.get().expect("parameter bound").1.clone())
            }
            Self::Literal(v) => Ok(v.clone()),
            Self::Threads(n) => Ok(Value::Int(*n.get().expect("statement initialized"))),
            Self::Neg(x) => x.eval(row)?.unary(false),
            Self::Regex(call) => call.eval(row),
            Self::Floor(x) => match x.eval(row)? {
                Value::Float(n) => Ok(Value::Float(n.floor())),
                Value::Null => Ok(Value::Null),
                n => Ok(Value::Real(n.real()?.floor())),
            },
            Self::Abs(x) => x.eval(row)?.unary(true),
            Self::Random(stream) => Ok(stream.draw()),
            Self::SetSeed(connection, seed) => connection.set(seed.eval(row)?),
            Self::Cast(x, t) => x.eval(row)?.cast(*t),
            Self::TryCast(x, t) => Ok(x.eval(row)?.cast(*t).unwrap_or(Value::Null)),
            Self::Slash(..) => Err("unbound division".into()),
            Self::Binary(l, op, r) => {
                let left = match l.as_ref() {
                    Self::Literal(v) => v,
                    Self::Slot(i) => &row[*i],
                    _ => &l.eval(row)?,
                };
                let right = match r.as_ref() {
                    Self::Literal(v) => v,
                    Self::Slot(i) => &row[*i],
                    _ => &r.eval(row)?,
                };
                left.binary(op, right)
            }
            Self::Between(args) => {
                let [input, lower, upper] = args.as_ref();
                let value = input.eval(row)?;
                let ge = value.binary(&Token::GtEq, &lower.eval(row)?)?;
                let le = value.binary(&Token::LtEq, &upper.eval(row)?)?;
                and(ge, le)
            }
            Self::Not(x) => match x.eval(row)? {
                Value::Null => Ok(Value::Null),
                Value::Bool(b) => Ok(Value::Bool(!b)),
                _ => Err("expected boolean NOT operand".into()),
            },
            Self::Or(l, r) => match (l.eval(row)?, r.eval(row)?) {
                (Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(a || b)),
                (Value::Null, Value::Bool(true)) | (Value::Bool(true), Value::Null) => {
                    Ok(Value::Bool(true))
                }
                (Value::Null, Value::Null | Value::Bool(false))
                | (Value::Bool(false), Value::Null) => Ok(Value::Null),
                _ => Err("expected boolean OR operands".into()),
            },
            Self::And(l, r) => and(l.eval(row)?, r.eval(row)?),
        }
    }
}

fn and(left: Value, right: Value) -> Result<Value> {
    match (left, right) {
        (Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(a && b)),
        (Value::Null, Value::Bool(false)) | (Value::Bool(false), Value::Null) => {
            Ok(Value::Bool(false))
        }
        (Value::Null, Value::Null | Value::Bool(true)) | (Value::Bool(true), Value::Null) => {
            Ok(Value::Null)
        }
        _ => Err("expected boolean AND operands".into()),
    }
}
impl Session {
    /// Execute a semicolon-separated batch against this in-memory catalog.
    pub fn execute(&mut self, sql: &str) -> Result<Vec<Output>> {
        self.commands(sql)?
            .into_iter()
            .map(|s| self.run(s))
            .collect()
    }
    /// Enforce the one-statement contract before evaluating a test record.
    pub fn execute_one(&mut self, sql: &str) -> Result<Output> {
        let mut statements = self.commands(sql)?;
        if statements.len() != 1 {
            return Err("expected exactly one statement".into());
        }
        self.run(statements.remove(0))
    }
    fn parse(&self, sql: &str) -> Result<Vec<Command>> {
        let mut tokens = numeric::tokenize(sql)?;
        tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
        let mut parser = Parser {
            random: self.random.clone(),
            tokens: tokens.into_iter(),
            ..Default::default()
        };
        let mut results = vec![];
        while parser.peek() != &Token::EOF {
            if parser.eat(Token::SemiColon) {
                continue;
            }
            parser.expanded_tokens = 0;
            let stmt = parser.command()?;
            if !parser.inputs.is_empty() {
                return Err("subqueries require a query or mutation".into());
            }
            if parser.peek() != &Token::EOF {
                parser.expect(Token::SemiColon)?
            }
            results.push(parser.bind_error.take().map_or(stmt, Command::BindError));
        }
        Ok(results)
    }
}

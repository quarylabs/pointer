mod blob;
mod like;
mod prepared;
mod query;
mod regexp;
mod threads;
mod transaction;
mod value;
mod variables;
use query::StoredTable;
use sqlparser::{
    dialect::DuckDbDialect,
    tokenizer::{Token, Tokenizer},
};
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
    variables: HashMap<String, (Type, Value)>,
    prepared: HashMap<String, prepared::Template>,
    committed: Arc<Mutex<Catalog>>,
    transaction: Option<Transaction>,
}

#[derive(Clone, Default)]
struct Catalog {
    schema_only: bool,
    threads: Arc<threads::Threads>,
    tables: HashMap<String, Arc<StoredTable>>,
}

#[derive(Default)]
struct Parser {
    in_scalar: bool,
    lookups: Vec<variables::Lookup>,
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
            Some(Token::Word(w)) => Type::parse(&w.value),
            _ => Err("expected type".into()),
        }
    }
    fn expr(&mut self, min: u8, depth: u8) -> Result<Expr> {
        if depth > 64 {
            return Err("expression depth limit".into());
        }
        let mut left = if let Some(slot) = self.qualify_window()? {
            Expr::Slot(slot)
        } else if self.keyword("not") {
            Expr::Not(Box::new(self.expr(3, depth + 1)?))
        } else if self.eat(Token::LParen) {
            let x = if self.at_keyword(0, "select") {
                if self.in_scalar {
                    return Err("nested scalar subqueries not supported".into());
                }
                self.in_scalar = true;
                let windows = self.qualify_windows.take();
                let query = self.query(0)?;
                self.qualify_windows = windows;
                self.in_scalar = false;
                Expr::Scalar(Box::new(query))
            } else {
                self.expr(0, depth + 1)?
            };
            self.expect(Token::RParen)?;
            x
        } else if self.eat(Token::Minus) {
            Expr::Neg(Box::new(self.expr(8, depth + 1)?))
        } else if self.function("getvariable") {
            // Resolve names before rows exist, never against QUALIFY window slots.
            let windows = self.qualify_windows.take();
            let name = self.expr(0, depth + 1)?;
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
            threads::check_name(&name)?;
            self.expect(Token::RParen)?;
            Expr::Threads(self.current_threads.get_or_insert_default().clone())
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
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::TypeOf(Box::new(x))
        } else if matches!(
            self.tokens.as_slice().get(1),
            Some(Token::SingleQuotedString(_))
        ) && (self.keyword("blob") || self.keyword("bytea"))
        {
            let Some(Token::SingleQuotedString(s)) = self.tokens.next() else {
                unreachable!()
            };
            Expr::Cast(Box::new(Expr::Literal(Value::Text(s))), Type::Blob)
        } else if self.function("abs") {
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::Abs(Box::new(x))
        } else if self.keyword("cast") {
            self.expect(Token::LParen)?;
            let x = self.expr(0, depth + 1)?;
            if !self.keyword("as") {
                return Err("expected AS".into());
            }
            let ty = self.ty()?;
            self.expect(Token::RParen)?;
            Expr::Cast(Box::new(x), ty)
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
        loop {
            if self.eat(Token::DoubleColon) {
                left = Expr::Cast(Box::new(left), self.ty()?);
            } else if min <= 1 && self.keyword("or") {
                left = Expr::Or(Box::new(left), Box::new(self.expr(2, depth + 1)?));
            } else if min <= 2 && self.keyword("and") {
                left = Expr::And(Box::new(left), Box::new(self.expr(3, depth + 1)?));
            } else if min <= 4
                && let Some(op) = self.like_operator()?
            {
                let mut args = vec![left, self.expr(5, depth + 1)?];
                if self.keyword("escape") {
                    args.push(self.expr(5, depth + 1)?);
                }
                left = Expr::Like(op, args);
            } else if min <= 4
                && (self.at_keyword(0, "between")
                    || self.at_keyword(0, "not") && self.at_keyword(1, "between"))
            {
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
                left = Expr::Binary(Box::new(left), op, Box::new(right));
            }
            chain += 1;
            if chain > 64 {
                return Err("expression length limit".into());
            }
        }
        Ok(left)
    }
}
enum Expr {
    Scalar(Box<query::Query>),
    Concat(Vec<Expr>),
    TypeOf(Box<Expr>),
    OctetLength(Box<Expr>),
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
    Cast(Box<Expr>, Type),
    Binary(Box<Expr>, Token, Box<Expr>),
    Between(Box<[Expr; 3]>),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}
impl Expr {
    fn depends_only_on(&self, slot: usize) -> bool {
        match self {
            Self::Scalar(_) | Self::TypeOf(_) => true,
            Self::Like(_, args) | Self::Concat(args) => {
                args.iter().all(|arg| arg.depends_only_on(slot))
            }
            Self::Regex(call) => call.args.iter().all(|arg| arg.depends_only_on(slot)),
            Self::Slot(i) => *i == slot,
            Self::Variable(_) | Self::Parameter(_) | Self::Literal(_) | Self::Threads(_) => true,
            Self::Column(..) => false,
            Self::OctetLength(x)
            | Self::Not(x)
            | Self::IsNull(x, _)
            | Self::Neg(x)
            | Self::Abs(x)
            | Self::Cast(x, _) => x.depends_only_on(slot),
            Self::Between(args) => args.iter().all(|x| x.depends_only_on(slot)),
            Self::Binary(l, _, r) | Self::And(l, r) | Self::Or(l, r) => {
                l.depends_only_on(slot) && r.depends_only_on(slot)
            }
        }
    }
    fn bind(
        &mut self,
        names: &[(Option<String>, String)],
        columns: &[Type],
        catalog: Option<&Catalog>,
    ) -> Result<()> {
        self.bind_scope(names, columns, catalog, &mut [], 0)
    }
    fn bind_scope(
        &mut self,
        names: &[(Option<String>, String)],
        columns: &[Type],
        catalog: Option<&Catalog>,
        aliases: &mut [query::SelectAlias],
        offset: usize,
    ) -> Result<()> {
        match self {
            Self::Scalar(q) => {
                let catalog = catalog.ok_or("scalar subquery outside SELECT")?;
                *self = catalog.scalar(std::mem::take(q))?;
            }
            Self::TypeOf(x) => {
                // Type-only references must not schedule QUALIFY alias evaluation.
                x.bind_scope(names, columns, catalog, &mut aliases.to_vec(), offset)?;
                *self = Self::Literal(Value::Text(x.ty(columns).sql_name()?));
            }
            Self::OctetLength(x) => {
                x.bind_scope(names, columns, catalog, aliases, offset)?;
                if let Self::Literal(Value::Text(s)) = x.as_mut() {
                    **x = Self::Literal(Value::Blob(blob::parse(s)?));
                } else if !matches!(x.ty(columns), Type::Blob | Type::Null) {
                    return Err("octet_length expects a BLOB".into());
                }
            }
            Self::Like(_, args) | Self::Concat(args) => {
                for arg in args {
                    arg.bind_scope(names, columns, catalog, aliases, offset)?;
                }
            }
            Self::Regex(call) => {
                call.bind_pattern()?;
                for arg in &mut call.args {
                    arg.bind_scope(names, columns, catalog, aliases, offset)?;
                }
            }
            Self::Column(qualifier, name) => {
                let mut slots = names
                    .iter()
                    .enumerate()
                    .filter(|(_, (q, n))| n == name && (qualifier.is_none() || q == qualifier));
                let slot = if let Some((i, _)) = slots.next() {
                    i
                } else if qualifier.as_deref().is_none_or(|q| q == "alias") {
                    let mut matches = aliases.iter_mut().filter(|a| a.name == *name);
                    let alias = matches
                        .next()
                        .ok_or_else(|| format!("unknown column {name}"))?;
                    if matches.next().is_some() {
                        return Err(format!("ambiguous alias {name}"));
                    }
                    alias.used = true;
                    names.len() + alias.slot
                } else {
                    return Err(format!("unknown column {name}"));
                };
                if slots.next().is_some() {
                    return Err(format!("ambiguous column {name}"));
                }
                *self = Self::Slot(offset + slot);
            }
            Self::Not(x) | Self::IsNull(x, _) | Self::Neg(x) | Self::Abs(x) | Self::Cast(x, _) => {
                x.bind_scope(names, columns, catalog, aliases, offset)?
            }
            Self::Between(args) => {
                for x in args.iter_mut() {
                    x.bind_scope(names, columns, catalog, aliases, offset)?;
                }
            }
            Self::Binary(l, _, r) | Self::And(l, r) | Self::Or(l, r) => {
                l.bind_scope(names, columns, catalog, aliases, offset)?;
                r.bind_scope(names, columns, catalog, aliases, offset)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn ty(&self, columns: &[Type]) -> Type {
        match self {
            Self::Column(..) => unreachable!("unbound expression"),
            Self::Slot(i) => columns[*i],
            Self::Variable(slot) | Self::Parameter(slot) => slot.get().expect("parameter bound").0,
            Self::Literal(v) => v.ty(),
            Self::Threads(_) | Self::OctetLength(_) => Type::Int,
            Self::Concat(_) | Self::TypeOf(_) => Type::Text,
            Self::Scalar(_) => Type::Mixed,
            Self::Like(..) => Type::Bool,
            Self::Between(_) | Self::Not(_) | Self::IsNull(..) | Self::And(..) | Self::Or(..) => {
                Type::Bool
            }
            Self::Cast(_, t) => *t,
            Self::Regex(call) => call.ty(),
            Self::Neg(x) | Self::Abs(x) => x.ty(columns),
            Self::Binary(l, op, r) => match op {
                Token::StringConcat => match (l.ty(columns), r.ty(columns)) {
                    (Type::Blob, Type::Blob) => Type::Blob,
                    (Type::Null, _) | (_, Type::Null) => Type::Null,
                    (Type::MixedWithBlob, Type::MixedWithBlob | Type::Blob)
                    | (Type::Blob, Type::MixedWithBlob) => Type::MixedWithBlob,
                    _ => Type::Text,
                },
                Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq => {
                    Type::Bool
                }
                _ => match (l.ty(columns), r.ty(columns)) {
                    (Type::Float, Type::Float) => Type::Float,
                    _ if *op == Token::Div => Type::Double,
                    (Type::Int, Type::Int) => Type::Int,
                    (Type::Null, t) | (t, Type::Null) => t,
                    (a, b) if a.is_mixed() || b.is_mixed() => Type::Mixed,
                    _ => Type::Double,
                },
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
    fn matches_filter(&self, row: &[Value]) -> Result<bool> {
        if let Some((slot, key)) = self.integer_equality()
            && let Value::Int(value) = row[slot]
        {
            return Ok(value == key);
        }
        if let Self::Or(l, r) = self {
            return Ok(l.matches_filter(row)? || r.matches_filter(row)?);
        }
        if let Self::And(l, r) = self {
            return Ok(l.matches_filter(row)? && r.matches_filter(row)?);
        }
        match self.eval(row)? {
            Value::Bool(b) => Ok(b),
            Value::Null => Ok(false),
            _ => Err("expected boolean filter".into()),
        }
    }
    fn eval(&self, row: &[Value]) -> Result<Value> {
        match self {
            Self::Scalar(_) | Self::TypeOf(_) => Err("expression requires binding".into()),
            Self::Concat(args) => {
                use std::fmt::Write;
                let mut text = String::new();
                for arg in args {
                    let value = arg.eval(row)?;
                    if value != Value::Null {
                        write!(text, "{value}").unwrap();
                    }
                }
                Ok(Value::Text(text))
            }
            Self::OctetLength(x) => match x.eval(row)? {
                Value::Null => Ok(Value::Null),
                Value::Blob(bytes) => Ok(Value::Int(
                    bytes.len().try_into().map_err(|_| "integer overflow")?,
                )),
                _ => Err("octet_length expects a BLOB".into()),
            },
            Self::Slot(i) => Ok(row[*i].clone()),
            Self::Column(_, name) => Err(format!("unbound column {name}")),
            Self::Like(op, args) => op.eval(args, row),
            Self::IsNull(x, negated) => Ok(Value::Bool((x.eval(row)? == Value::Null) != *negated)),
            Self::Variable(slot) | Self::Parameter(slot) => {
                Ok(slot.get().expect("parameter bound").1.clone())
            }
            Self::Literal(v) => Ok(v.clone()),
            Self::Threads(n) => Ok(Value::Int(*n.get().expect("statement initialized"))),
            Self::Neg(x) => x.eval(row)?.unary(false),
            Self::Regex(call) => call.eval(row),
            Self::Abs(x) => x.eval(row)?.unary(true),
            Self::Cast(x, t) => x.eval(row)?.cast(*t),
            Self::Binary(l, op, r) => l.eval(row)?.binary(op, r.eval(row)?),
            Self::Between(args) => {
                let [input, lower, upper] = args.as_ref();
                let value = input.eval(row)?;
                let ge = value.clone().binary(&Token::GtEq, lower.eval(row)?)?;
                let le = value.binary(&Token::LtEq, upper.eval(row)?)?;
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
    fn parse(sql: &str) -> Result<Vec<Command>> {
        let mut tokens = Tokenizer::new(&DuckDbDialect {}, sql)
            .tokenize()
            .map_err(|e| e.to_string())?;
        tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
        let mut parser = Parser {
            tokens: tokens.into_iter(),
            ..Default::default()
        };
        let mut results = vec![];
        while parser.peek() != &Token::EOF {
            if parser.eat(Token::SemiColon) {
                continue;
            }
            let stmt = parser.command()?;
            if parser.peek() != &Token::EOF {
                parser.expect(Token::SemiColon)?
            }
            results.push(stmt);
        }
        Ok(results)
    }
}

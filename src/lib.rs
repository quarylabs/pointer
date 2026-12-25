mod query;
mod threads;
mod transaction;
mod value;
use query::{StoredTable, membership};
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
    committed: Arc<Mutex<Catalog>>,
    transaction: Option<Transaction>,
}

#[derive(Clone, Default)]
struct Catalog {
    threads: Arc<threads::Threads>,
    tables: HashMap<String, Arc<StoredTable>>,
}

struct Parser {
    inputs: Vec<membership::Input>,
    query_depth: u8,
    outer_depth: u8,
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
        if depth + self.outer_depth > 64 {
            return Err("expression depth limit".into());
        }
        let mut left = if self.keyword("not") {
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
            Expr::Neg(Box::new(self.expr(7, depth + 1)?))
        } else if self.function("current_setting") {
            let Some(Token::SingleQuotedString(name)) = self.tokens.next() else {
                return Err("expected setting name".into());
            };
            threads::check_name(&name)?;
            self.expect(Token::RParen)?;
            Expr::Threads(self.current_threads.get_or_insert_default().clone())
        } else if self.keyword("abs") {
            self.expect(Token::LParen)?;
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
            } else if min <= 2 && self.keyword("and") {
                left = Expr::And(Box::new(left), Box::new(self.expr(3, depth + 1)?));
            } else if min <= 4
                && (self.at_keyword(0, "in")
                    || self.at_keyword(0, "not") && self.at_keyword(1, "in"))
            {
                left = self.membership(left, depth)?;
            } else if min <= 3 && self.keyword("is") {
                let negated = self.keyword("not");
                self.require("null")?;
                left = Expr::IsNull(Box::new(left), negated);
            } else {
                let prec = match self.peek() {
                    Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq => 3,
                    Token::Plus | Token::Minus => 5,
                    Token::Mul | Token::Div | Token::DuckIntDiv | Token::Mod => 6,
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
#[derive(Clone)]
struct Binding {
    table: Option<String>,
    name: String,
    bare: bool,
}
impl Binding {
    fn new(table: Option<String>, name: String) -> Self {
        Self {
            table,
            name,
            bare: true,
        }
    }
}

#[derive(Clone)]
enum Expr {
    Threads(Arc<OnceLock<i32>>),
    Column(Option<String>, String),
    Slot(usize),
    IsNull(Box<Expr>, bool),
    In(Box<membership::Predicate>),
    Scalar(membership::Scalar),
    Exists(membership::Exists),
    Probe(Box<membership::Probe>),

    Literal(Value),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    Abs(Box<Expr>),
    Cast(Box<Expr>, Type),
    Binary(Box<Expr>, Token, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
}
impl Expr {
    fn slots_match(&self, allowed: &dyn Fn(usize) -> bool) -> bool {
        match self {
            Self::Slot(i) => allowed(*i),
            Self::Literal(_) | Self::Threads(_) | Self::Scalar(_) => true,
            Self::Column(..) | Self::Exists(_) => false,
            Self::Probe(p) => p.slots_match(allowed),
            Self::In(p) => p.slots_match(allowed),
            Self::Not(x) | Self::IsNull(x, _) | Self::Neg(x) | Self::Abs(x) | Self::Cast(x, _) => {
                x.slots_match(allowed)
            }
            Self::Binary(l, _, r) | Self::And(l, r) => {
                l.slots_match(allowed) && r.slots_match(allowed)
            }
        }
    }
    fn bind(&mut self, names: &[crate::Binding], columns: &[Type]) -> Result<()> {
        match self {
            Self::Column(qualifier, name) => {
                let mut slots = names.iter().enumerate().filter(|(_, b)| {
                    &b.name == name
                        && if qualifier.is_none() {
                            b.bare
                        } else {
                            &b.table == qualifier
                        }
                });
                let slot = slots
                    .next()
                    .ok_or_else(|| format!("unknown column {name}"))?
                    .0;
                if slots.next().is_some() {
                    return Err(format!("ambiguous column {name}"));
                }
                *self = Self::Slot(slot);
            }
            Self::Exists(cell) => {
                *self = cell
                    .get()
                    .ok_or("unresolved EXISTS")?
                    .bind(names, columns)?
            }
            Self::Scalar(cell) if cell.get().is_none() => {
                return Err("unresolved scalar subquery".into());
            }
            Self::In(p) => p.bind(names, columns)?,
            Self::Not(x) | Self::IsNull(x, _) | Self::Neg(x) | Self::Abs(x) | Self::Cast(x, _) => {
                x.bind(names, columns)?
            }
            Self::Binary(l, _, r) | Self::And(l, r) => {
                l.bind(names, columns)?;
                r.bind(names, columns)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn ty(&self, columns: &[Type]) -> Type {
        match self {
            Self::Column(..) => unreachable!("unbound expression"),
            Self::Slot(i) => columns[*i],
            Self::Literal(v) => v.ty(),
            Self::Threads(_) => Type::Int,
            Self::Scalar(cell) => cell.get().expect("materialized subquery").0,
            Self::Exists(_)
            | Self::Probe(_)
            | Self::Not(_)
            | Self::In(_)
            | Self::IsNull(..)
            | Self::And(..) => Type::Bool,
            Self::Cast(_, t) => *t,
            Self::Neg(x) | Self::Abs(x) => x.ty(columns),
            Self::Binary(l, op, r) => match op {
                Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq => {
                    Type::Bool
                }
                _ => match (l.ty(columns), r.ty(columns)) {
                    (Type::Float, Type::Float) => Type::Float,
                    _ if *op == Token::Div => Type::Double,
                    (Type::Int, Type::Int) => Type::Int,
                    (Type::Null, t) | (t, Type::Null) => t,
                    (Type::Mixed, _) | (_, Type::Mixed) => Type::Mixed,
                    _ => Type::Double,
                },
            },
        }
    }
    fn matches_filter(&self, row: &[Value]) -> Result<bool> {
        if let Self::In(p) = self {
            return Ok(p.eval(row, true)? == Value::Bool(true));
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
            Self::Slot(i) => Ok(row[*i].clone()),
            Self::Column(_, name) => Err(format!("unbound column {name}")),
            Self::In(p) => p.eval(row, false),
            Self::Scalar(cell) => Ok(cell.get().ok_or("unresolved scalar subquery")?.1.clone()),
            Self::Not(x) => match x.eval(row)? {
                Value::Null => Ok(Value::Null),
                Value::Bool(b) => Ok(Value::Bool(!b)),
                _ => Err("expected boolean NOT operand".into()),
            },
            Self::Exists(_) => Err("unresolved EXISTS".into()),
            Self::Probe(p) => p.eval(row),
            Self::IsNull(x, negated) => Ok(Value::Bool((x.eval(row)? == Value::Null) != *negated)),
            Self::Literal(v) => Ok(v.clone()),
            Self::Threads(n) => Ok(Value::Int(*n.get().expect("statement initialized"))),
            Self::Neg(x) => x.eval(row)?.unary(false),
            Self::Abs(x) => x.eval(row)?.unary(true),
            Self::Cast(x, t) => x.eval(row)?.cast(*t),
            Self::Binary(l, op, r) => l.eval(row)?.binary(op, r.eval(row)?),
            Self::And(l, r) => match (l.eval(row)?, r.eval(row)?) {
                (Value::Bool(a), Value::Bool(b)) => Ok(Value::Bool(a && b)),
                (Value::Null, Value::Bool(false)) | (Value::Bool(false), Value::Null) => {
                    Ok(Value::Bool(false))
                }
                (Value::Null, Value::Null | Value::Bool(true))
                | (Value::Bool(true), Value::Null) => Ok(Value::Null),
                _ => Err("expected boolean AND operands".into()),
            },
        }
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
            current_threads: None,
            inputs: vec![],
            query_depth: 0,
            outer_depth: 0,
            tokens: tokens.into_iter(),
        };
        let mut results = vec![];
        while parser.peek() != &Token::EOF {
            if parser.eat(Token::SemiColon) {
                continue;
            }
            let stmt = parser.command()?;
            if !parser.inputs.is_empty() {
                return Err("subqueries require a query context".into());
            }
            if parser.peek() != &Token::EOF {
                parser.expect(Token::SemiColon)?
            }
            results.push(stmt);
        }
        Ok(results)
    }
}

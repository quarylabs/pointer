mod array;
pub use array::Sequence;
use array::Shape;
mod query;
mod threads;
mod transaction;
mod value;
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
    committed: Arc<Mutex<Catalog>>,
    transaction: Option<Transaction>,
}

#[derive(Clone, Default)]
struct Catalog {
    threads: Arc<threads::Threads>,
    tables: HashMap<String, Arc<StoredTable>>,
}

struct Parser {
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
    fn keyword(&mut self, k: &str) -> bool {
        if matches!(self.peek(), Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(k))
        {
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
        let mut ty = match self.tokens.next() {
            Some(Token::Word(w)) => Type::parse(&w.value)?,
            _ => return Err("expected type".into()),
        };
        while self.eat(Token::LBracket) {
            let shape = if self.eat(Token::RBracket) {
                Shape::List
            } else {
                let Some(Token::Number(n, false)) = self.tokens.next() else {
                    return Err("expected array size".into());
                };
                self.expect(Token::RBracket)?;
                Shape::Array(n.parse().map_err(|_| "invalid array size")?)
            };
            ty = ty.sequence(shape);
            if ty == Type::Mixed {
                return Err("invalid array size or nesting depth".into());
            }
        }
        Ok(ty)
    }
    fn pack(&mut self, depth: u8, fixed: bool) -> Result<Expr> {
        let end = if fixed {
            Token::RParen
        } else {
            Token::RBracket
        };
        let mut args = vec![];
        if !self.eat(end.clone()) {
            loop {
                args.push(self.expr(0, depth + 1)?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(end)?;
        }
        if fixed && !(1..=100_000).contains(&args.len()) {
            return Err("invalid array size".into());
        }
        let shape = if fixed {
            Shape::Array(args.len())
        } else {
            Shape::List
        };
        Ok(Expr::Pack(args, shape))
    }
    fn expr(&mut self, min: u8, depth: u8) -> Result<Expr> {
        if depth > 64 {
            return Err("expression depth limit".into());
        }
        let mut left = if self.function("array_value") {
            self.pack(depth, true)?
        } else if self.eat(Token::LBracket)
            || (self.tokens.as_slice().get(1) == Some(&Token::LBracket)
                && self.keyword("array")
                && self.eat(Token::LBracket))
        {
            self.pack(depth, false)?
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
        } else if let Token::Word(w) = self.peek()
            && w.quote_style.is_none()
            && (w.value.eq_ignore_ascii_case("cast") || w.value.eq_ignore_ascii_case("try_cast"))
        {
            let fallible = w.value.eq_ignore_ascii_case("try_cast");
            self.tokens.next();
            self.expect(Token::LParen)?;
            let x = self.expr(0, depth + 1)?;
            if !self.keyword("as") {
                return Err("expected AS".into());
            }
            let ty = self.ty()?;
            self.expect(Token::RParen)?;
            if fallible && !matches!(ty, Type::Sequence(..)) {
                return Err("TRY_CAST requires an array or list target".into());
            }
            Expr::Cast(Box::new(x), ty, fallible)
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
                left = Expr::Cast(Box::new(left), self.ty()?, false);
            } else if min <= 2 && self.keyword("and") {
                left = Expr::And(Box::new(left), Box::new(self.expr(3, depth + 1)?));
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
enum Expr {
    Pack(Vec<Expr>, Shape),
    Threads(Arc<OnceLock<i32>>),
    Column(Option<String>, String),
    Slot(usize),
    IsNull(Box<Expr>, bool),

    Literal(Value),
    Neg(Box<Expr>),
    Abs(Box<Expr>),
    Cast(Box<Expr>, Type, bool),
    Binary(Box<Expr>, Token, Box<Expr>),
    And(Box<Expr>, Box<Expr>),
}
impl Expr {
    fn depends_only_on(&self, slot: usize) -> bool {
        match self {
            Self::Pack(args, _) => args.iter().all(|x| x.depends_only_on(slot)),
            Self::Slot(i) => *i == slot,
            Self::Literal(_) | Self::Threads(_) => true,
            Self::Column(..) => false,
            Self::IsNull(x, _) | Self::Neg(x) | Self::Abs(x) | Self::Cast(x, ..) => {
                x.depends_only_on(slot)
            }
            Self::Binary(l, _, r) | Self::And(l, r) => {
                l.depends_only_on(slot) && r.depends_only_on(slot)
            }
        }
    }
    fn bind(&mut self, names: &[(Option<String>, String)]) -> Result<()> {
        match self {
            Self::Pack(args, _) => {
                for x in args {
                    x.bind(names)?;
                }
            }
            Self::Column(qualifier, name) => {
                let mut slots = names
                    .iter()
                    .enumerate()
                    .filter(|(_, (q, n))| n == name && (qualifier.is_none() || q == qualifier));
                let slot = slots
                    .next()
                    .ok_or_else(|| format!("unknown column {name}"))?
                    .0;
                if slots.next().is_some() {
                    return Err(format!("ambiguous column {name}"));
                }
                *self = Self::Slot(slot);
            }
            Self::IsNull(x, _) | Self::Neg(x) | Self::Abs(x) | Self::Cast(x, ..) => {
                x.bind(names)?
            }
            Self::Binary(l, _, r) | Self::And(l, r) => {
                l.bind(names)?;
                r.bind(names)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn ty(&self, columns: &[Type]) -> Type {
        match self {
            Self::Column(..) => unreachable!("unbound expression"),
            Self::Pack(args, shape) => args
                .iter()
                .map(|x| x.ty(columns))
                .fold(Type::Null, Type::common)
                .sequence(*shape),
            Self::Slot(i) => columns[*i].clone(),
            Self::Literal(v) => v.ty(),
            Self::Threads(_) => Type::Int,
            Self::IsNull(..) | Self::And(..) => Type::Bool,
            Self::Cast(_, t, _) => t.clone(),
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
            Self::Pack(args, shape) => {
                let values = args
                    .iter()
                    .map(|x| x.eval(row))
                    .collect::<Result<Vec<_>>>()?;
                let ty = values
                    .iter()
                    .map(Value::ty)
                    .fold(Type::Null, Type::common)
                    .sequence(*shape);
                Sequence::build(ty, values, false)
            }
            Self::Slot(i) => Ok(row[*i].clone()),
            Self::Column(_, name) => Err(format!("unbound column {name}")),
            Self::IsNull(x, negated) => Ok(Value::Bool((x.eval(row)? == Value::Null) != *negated)),
            Self::Literal(v) => Ok(v.clone()),
            Self::Threads(n) => Ok(Value::Int(*n.get().expect("statement initialized"))),
            Self::Neg(x) => x.eval(row)?.unary(false),
            Self::Abs(x) => x.eval(row)?.unary(true),
            Self::Cast(x, t, true) => x.eval(row)?.try_cast(t.clone()),
            Self::Cast(x, t, false) => x.eval(row)?.cast(t.clone()),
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
            tokens: tokens.into_iter(),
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

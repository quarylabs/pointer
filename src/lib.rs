mod value;
use sqlparser::{
    dialect::DuckDbDialect,
    tokenizer::{Token, Tokenizer},
};
use value::Type;
pub use value::Value;

type Result<T> = std::result::Result<T, String>;
pub type Row = Vec<Value>;

#[derive(Debug)]
pub struct Output {
    pub names: Vec<String>,
    pub rows: Vec<Row>,
}

#[derive(Default)]
pub struct Session {}

struct Parser {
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
        match self.tokens.next() {
            Some(Token::Word(w)) => Type::parse(&w.value),
            _ => Err("expected type".into()),
        }
    }
    fn expr(&mut self, min: u8, depth: u8) -> Result<Expr> {
        if depth > 64 {
            return Err("expression depth limit".into());
        }
        let mut left = if self.eat(Token::LParen) {
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            x
        } else if self.eat(Token::Minus) {
            Expr::Neg(Box::new(self.expr(7, depth + 1)?))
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
        } else if self.keyword("null") {
            Expr::Literal(Value::Null)
        } else {
            match self.tokens.next() {
                Some(Token::Number(n, false)) => Expr::Literal(Value::number(&n)?),
                Some(Token::SingleQuotedString(s)) => Expr::Literal(Value::Text(s)),
                t => return Err(format!("unsupported expression {t:?}")),
            }
        };
        let mut chain = 0;
        loop {
            if self.eat(Token::DoubleColon) {
                left = Expr::Cast(Box::new(left), self.ty()?);
            } else {
                let prec = match self.peek() {
                    Token::Plus | Token::Minus => 5,
                    Token::Mul | Token::Div | Token::DuckIntDiv => 6,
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
    fn statement(&mut self) -> Result<Output> {
        if !self.keyword("select") {
            return Err("unsupported statement".into());
        }
        let mut row = vec![];
        loop {
            row.push(self.expr(0, 0)?.eval()?);
            if !self.eat(Token::Comma) {
                break;
            }
        }
        Ok(Output {
            names: vec![String::new(); row.len()],
            rows: vec![row],
        })
    }
}

enum Expr {
    Literal(Value),
    Neg(Box<Expr>),
    Abs(Box<Expr>),
    Cast(Box<Expr>, Type),
    Binary(Box<Expr>, Token, Box<Expr>),
}
impl Expr {
    fn eval(&self) -> Result<Value> {
        match self {
            Self::Literal(v) => Ok(v.clone()),
            Self::Neg(x) => x.eval()?.unary(false),
            Self::Abs(x) => x.eval()?.unary(true),
            Self::Cast(x, t) => x.eval()?.cast(*t),
            Self::Binary(l, op, r) => l.eval()?.binary(op, r.eval()?),
        }
    }
}
impl Session {
    pub fn execute(&mut self, sql: &str) -> Result<Vec<Output>> {
        let mut tokens = Tokenizer::new(&DuckDbDialect {}, sql)
            .tokenize()
            .map_err(|e| e.to_string())?;
        tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
        let mut parser = Parser {
            tokens: tokens.into_iter(),
        };
        let mut results = vec![];
        while parser.peek() != &Token::EOF {
            if parser.eat(Token::SemiColon) {
                continue;
            }
            let result = parser.statement()?;
            if parser.peek() != &Token::EOF {
                parser.expect(Token::SemiColon)?
            }
            results.push(result);
        }
        Ok(results)
    }
}

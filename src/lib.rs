mod unions;
pub use unions::Union;
mod structs;
pub use structs::Struct;
use structs::StructFn;
mod list;
pub use list::List;
use list::ListFn;
mod date;
pub use date::{Date, Timestamp};
mod decimal;
pub use decimal::Decimal;
mod conditional;
use conditional::Case;
mod numeric;
use numeric::NumericFn;
mod like;
mod prepared;
mod query;
mod regexp;
mod text;
mod threads;
mod transaction;
use text::TextFn;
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

mod error;
pub use error::Error;
type Result<T> = std::result::Result<T, Error>;
pub type Row = Vec<Value>;

#[derive(Debug, Clone, Default)]
pub struct Output {
    pub names: Vec<String>,
    pub rows: Vec<Row>,
}

#[derive(Default)]
pub struct Session {
    default_null_order: query::NullOrder,
    temporary_owner: bool,
    variables: HashMap<String, (Type, Value)>,
    prepared: HashMap<String, prepared::Template>,
    committed: Arc<Mutex<Catalog>>,
    transaction: Option<Transaction>,
}

#[derive(Clone, Default)]
struct Catalog {
    checkpoint: Option<Arc<Mutex<std::fs::File>>>,
    schema_only: bool,
    threads: Arc<threads::Threads>,
    tables: HashMap<String, Arc<StoredTable>>,
}

#[derive(Default)]
struct Parser {
    current_null_order: Option<Arc<OnceLock<query::NullOrder>>>,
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
            Err(format!("expected {t}, got {}", self.peek()).into())
        }
    }
    fn ty(&mut self) -> Result<Type> {
        self.nested_type(0)
    }
    fn nested_type(&mut self, depth: u8) -> Result<Type> {
        if depth > 64 {
            return Err("type depth limit".into());
        }
        let mut ty = match self.tokens.next() {
            Some(Token::Word(w))
                if w.quote_style.is_some() && w.value.eq_ignore_ascii_case("null") =>
            {
                Ok(Type::Null)
            }
            Some(Token::Word(w))
                if w.value.eq_ignore_ascii_case("struct")
                    || w.value.eq_ignore_ascii_case("row") =>
            {
                self.struct_type(depth, false)
            }
            Some(Token::Word(w)) if w.value.eq_ignore_ascii_case("union") => {
                let Type::Struct(schema) = self.struct_type(depth, false)? else {
                    unreachable!()
                };
                if !(1..=256).contains(&schema.fields.len()) {
                    return Err("expected 1 to 256 UNION members".into());
                }
                Ok(Type::Union(schema))
            }
            Some(Token::Word(w)) if w.value.eq_ignore_ascii_case("tuple") => {
                self.struct_type(depth, true)
            }
            Some(Token::Word(w))
                if matches!(
                    w.value.to_ascii_lowercase().as_str(),
                    "decimal" | "numeric" | "dec"
                ) =>
            {
                self.decimal_type()
            }
            Some(Token::Word(w)) => Type::parse(&w.value),
            _ => return Err("expected type".into()),
        }?;
        while self
            .tokens
            .as_slice()
            .starts_with(&[Token::LBracket, Token::RBracket])
        {
            self.tokens.next();
            self.tokens.next();
            ty = ty.list();
            if ty == Type::Mixed {
                return Err("list depth limit".into());
            }
        }
        if self.peek() == &Token::LBracket {
            return Err("fixed-size arrays not supported".into());
        }
        Ok(ty)
    }
    fn expr(&mut self, min: u8, depth: u8) -> Result<Expr> {
        if depth > 64 {
            return Err("expression depth limit".into());
        }
        let mut left = if let Some(slot) = self.qualify_window()? {
            Expr::Slot(slot)
        } else if self.keyword("not") {
            Expr::Not(Box::new(self.expr(3, depth + 1)?))
        } else if let Some(s) = self.struct_expr(depth)? {
            s
        } else if let Some(list) = self.list_expr(depth)? {
            list
        } else if self
            .tokens
            .as_slice()
            .starts_with(&[Token::LParen, Token::RParen])
        {
            self.tokens.next();
            self.tokens.next();
            Expr::StructCall(StructFn::Pack(false, vec![]), vec![], Type::Null)
        } else if self.eat(Token::LParen) {
            let x = self.expr(0, depth + 1)?;
            if self.eat(Token::Comma) {
                let mut args = vec![x];
                while self.peek() != &Token::RParen {
                    args.push(self.expr(0, depth + 1)?);
                    if !self.eat(Token::Comma) {
                        break;
                    }
                }
                self.expect(Token::RParen)?;
                Expr::StructCall(
                    StructFn::Pack(false, vec![None; args.len()]),
                    args,
                    Type::Null,
                )
            } else {
                self.expect(Token::RParen)?;
                x
            }
        } else if self.eat(Token::Plus) {
            Expr::Numeric(
                NumericFn::Positive,
                vec![self.expr(8, depth + 1)?],
                Type::Null,
            )
        } else if self.eat(Token::Minus) {
            // Include the sign when sizing a literal, but postfix casts bind first.
            if let [Token::Number(n, false), rest @ ..] = self.tokens.as_slice()
                && !matches!(
                    rest.first(),
                    Some(Token::DoubleColon | Token::ExclamationMark)
                )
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
            && w.quote_style.is_none()
            && matches!(
                w.value.to_ascii_lowercase().as_str(),
                "if" | "ifnull" | "coalesce" | "nullif"
            )
        {
            self.conditional_call(depth + 1)?
        } else if self.function("typeof") {
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::TypeOf(Box::new(x), Type::Null)
        } else if let [Token::Word(w), Token::LParen, ..] = self.tokens.as_slice()
            && w.quote_style.is_none()
            && let Some(op) = numeric::arithmetic(&w.value)
        {
            self.tokens.next();
            self.tokens.next();
            let l = self.expr(0, depth + 1)?;
            self.expect(Token::Comma)?;
            let r = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::Binary(Box::new(l), op, Box::new(r))
        } else if let Some(expr) = self.calendar(depth)? {
            expr
        } else if let [Token::Word(w), Token::LParen, ..] = self.tokens.as_slice()
            && w.quote_style.is_none()
            && let Some(function) = NumericFn::parse(&w.value)
        {
            self.tokens.next();
            self.tokens.next();
            let mut args = vec![self.expr(0, depth + 1)?];
            if function.binary() {
                self.expect(Token::Comma)?;
                args.push(self.expr(0, depth + 1)?);
            }
            if matches!(function, NumericFn::DecimalDivision) && self.eat(Token::Comma) {
                args.push(self.expr(0, depth + 1)?);
            }
            self.expect(Token::RParen)?;
            Expr::Numeric(function, args, Type::Null)
        } else if self.function("position") {
            let needle = self.expr(0, depth + 1)?;
            self.require("in")?;
            let haystack = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::TextCall(TextFn::Instr, vec![haystack, needle])
        } else if let [Token::Word(w), Token::LParen, ..] = self.tokens.as_slice()
            && w.quote_style.is_none()
            && let Some(function) = TextFn::parse(&w.value)
        {
            self.tokens.next();
            self.tokens.next();
            let mut args = vec![self.expr(0, depth + 1)?];
            for _ in 1..function.arity() {
                self.expect(Token::Comma)?;
                let arg = self.expr(0, depth + 1)?;
                args.push(match (function, arg) {
                    (TextFn::Repeat, literal @ Expr::Literal(Value::Text(_))) => {
                        Expr::Cast(Box::new(literal), Type::BigInt, false)
                    }
                    (_, arg) => arg,
                });
            }
            self.expect(Token::RParen)?;
            Expr::TextCall(function, args)
        } else if self.function("concat") {
            let mut args = vec![self.expr(0, depth + 1)?];
            while self.eat(Token::Comma) {
                args.push(self.expr(0, depth + 1)?);
            }
            self.expect(Token::RParen)?;
            Expr::Concat(args)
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
        } else if self.function("abs") {
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            Expr::Abs(Box::new(x))
        } else if let [Token::Word(w), Token::LParen, ..] = self.tokens.as_slice()
            && w.quote_style.is_none()
            && (w.value.eq_ignore_ascii_case("cast") || w.value.eq_ignore_ascii_case("try_cast"))
        {
            let fallible = w.value.eq_ignore_ascii_case("try_cast");
            self.tokens.next();
            self.tokens.next();
            let x = self.expr(0, depth + 1)?;
            if !self.keyword("as") {
                return Err("expected AS".into());
            }
            let ty = self.ty()?;
            self.expect(Token::RParen)?;
            Expr::Cast(Box::new(x), ty, fallible)
        } else if let [Token::Word(w), Token::SingleQuotedString(_), ..] = self.tokens.as_slice()
            && matches!(
                w.value.to_ascii_lowercase().as_str(),
                "decimal" | "numeric" | "dec" | "date" | "timestamp" | "datetime"
            )
        {
            let ty = self.ty()?;
            let Some(Token::SingleQuotedString(text)) = self.tokens.next() else {
                unreachable!()
            };
            Expr::Cast(Box::new(Expr::Literal(Value::Text(text))), ty, false)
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
                t => return Err(format!("unsupported expression {t:?}").into()),
            }
        };
        let mut chain = 0;
        loop {
            if self.eat(Token::LBracket) {
                left = self.subscript(left, depth)?;
            } else if self.eat(Token::Period) {
                left = Expr::StructCall(
                    StructFn::Dot,
                    vec![left, Expr::Literal(Value::Text(self.ident()?))],
                    Type::Null,
                );
            } else if self.eat(Token::DoubleColon) {
                left = Expr::Cast(Box::new(left), self.ty()?, false);
            } else if self.eat(Token::ExclamationMark) {
                left = Expr::Numeric(NumericFn::Factorial, vec![left], Type::Null);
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
                    Token::Eq
                    | Token::DoubleEq
                    | Token::Neq
                    | Token::Lt
                    | Token::Gt
                    | Token::LtEq
                    | Token::GtEq => 3,
                    Token::StringConcat | Token::CaretAt => 4,
                    Token::Plus | Token::Minus => 5,
                    Token::Mul | Token::Div | Token::DuckIntDiv | Token::Mod => 6,
                    Token::Caret => 7,
                    _ => break,
                };
                if prec < min {
                    break;
                }
                let op = self.tokens.next().unwrap();
                let right = self.expr(prec + 1, depth + 1)?;
                left = match op {
                    Token::DoubleEq => Expr::Binary(Box::new(left), Token::Eq, Box::new(right)),
                    Token::Caret => Expr::Numeric(NumericFn::Pow, vec![left, right], Type::Null),
                    Token::CaretAt => Expr::TextCall(TextFn::Prefix, vec![left, right]),
                    Token::StringConcat => Expr::TextCall(TextFn::Concat, vec![left, right]),
                    _ => Expr::Binary(Box::new(left), op, Box::new(right)),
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
            return Err(format!("ambiguous column {name}").into());
        }
        Ok(found)
    }

    fn using_key(names: &[Self], name: &str) -> Result<(usize, usize)> {
        Self::lookup(names, &None, name)?.ok_or_else(|| format!("unknown column {name}").into())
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

enum Expr {
    StructCall(StructFn, Vec<Expr>, Type),
    ListCall(ListFn, Vec<Expr>, Type),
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
    Concat(Vec<Expr>),
    TypeOf(Box<Expr>, Type),
    Numeric(NumericFn, Vec<Expr>, Type),
    Calendar(date::Calendar, Vec<Expr>),
    TextCall(TextFn, Vec<Expr>),
    Cast(Box<Expr>, Type, bool),
    UnionCast(Box<Expr>, Type, std::sync::Arc<structs::Schema>, bool),
    Binary(Box<Expr>, Token, Box<Expr>),
    Between(Box<[Expr; 3]>),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}
// A lone integer literal can still adopt a narrow type. Two literals
// together resolve to their ordinary integer type.
#[derive(Clone)]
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
                if (matches!(t, Type::TinyInt | Type::SmallInt) || t.unsigned())
                    && Value::Int(n).cast(t.clone()).is_ok() =>
            {
                Self::Typed(t)
            }
            (left, next) => Self::Typed(left.resolve().common(next.resolve())),
        }
    }

    fn resolve(self) -> Type {
        match self {
            Self::Typed(t) => t,
            Self::Literal(_) => Type::Int,
        }
    }
}

impl Expr {
    fn depends_only_on(&self, slot: Option<usize>) -> bool {
        match self {
            Self::Case(case) => case.depends_only_on(slot),
            Self::StructCall(_, args, _)
            | Self::ListCall(_, args, _)
            | Self::Calendar(_, args)
            | Self::Numeric(_, args, _)
            | Self::Coalesce(args, _) => args.iter().all(|x| x.depends_only_on(slot)),
            Self::TextCall(_, args) | Self::Concat(args) | Self::Like(_, args) => {
                args.iter().all(|arg| arg.depends_only_on(slot))
            }
            Self::Regex(call) => call.args.iter().all(|arg| arg.depends_only_on(slot)),
            Self::Slot(i) => Some(*i) == slot,
            Self::Variable(_) | Self::Parameter(_) | Self::Literal(_) | Self::Threads(_) => true,
            Self::TypeOf(x, _) => x.depends_only_on(slot),
            Self::Column(..) => false,
            Self::Not(x)
            | Self::IsNull(x, _)
            | Self::Neg(x)
            | Self::Abs(x)
            | Self::UnionCast(x, ..)
            | Self::Cast(x, ..) => x.depends_only_on(slot),
            Self::Between(args) => args.iter().all(|x| x.depends_only_on(slot)),
            Self::Binary(l, _, r) | Self::And(l, r) | Self::Or(l, r) | Self::NullIf(l, r) => {
                l.depends_only_on(slot) && r.depends_only_on(slot)
            }
        }
    }
    fn bind(&mut self, names: &[Binding], columns: &[Type]) -> Result<()> {
        self.bind_scope(names, &mut [], 0, columns.len(), columns)
    }
    fn bind_scope(
        &mut self,
        names: &[Binding],
        aliases: &mut [query::SelectAlias],
        offset: usize,
        input_width: usize,
        columns: &[Type],
    ) -> Result<()> {
        match self {
            Self::Case(case) => case.bind(
                |x| x.bind_scope(names, aliases, offset, input_width, columns),
                columns,
            )?,
            Self::TypeOf(x, ty) => {
                // Resolve QUALIFY aliases without scheduling their values for evaluation.
                let used: Vec<_> = aliases.iter().map(|alias| alias.used).collect();
                x.bind_scope(names, aliases, offset, input_width, columns)?;
                for (alias, was_used) in aliases.iter_mut().zip(used) {
                    alias.used = was_used;
                }
                *ty = x.ty(columns);
                ty.sql_name()?;
            }
            Self::Calendar(function, args) => {
                for arg in args {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                    function.check(arg.ty(columns))?;
                }
            }
            Self::StructCall(function, args, ty) => {
                for arg in args.iter_mut() {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                if matches!(function, StructFn::Subscript)
                    && !matches!(args[0].ty(columns), Type::Struct(_))
                {
                    let ty = ListFn::Extract.bind(args, columns)?;
                    *self = Self::ListCall(ListFn::Extract, std::mem::take(args), ty);
                } else {
                    *ty = function.bind(args, columns)?;
                }
            }
            Self::ListCall(function, args, ty) => {
                for arg in args.iter_mut() {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                *ty = function.bind(args, columns)?;
            }
            Self::Numeric(function, args, ty) => {
                for arg in args.iter_mut() {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                *ty = function.bind(args, columns)?;
            }
            Self::TextCall(function, args) => {
                for arg in args.iter_mut() {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                if args.iter().any(|x| matches!(x.ty(columns), Type::List(..))) {
                    let op = match function {
                        TextFn::Contains => ListFn::Contains,
                        TextFn::Length => ListFn::Length,
                        TextFn::Concat => ListFn::Pipe,
                        _ => return Err("invalid list argument".into()),
                    };
                    let ty = op.bind(args, columns)?;
                    *self = Self::ListCall(op, std::mem::take(args), ty);
                    return Ok(());
                }
                for (i, arg) in args.iter().enumerate() {
                    function.check_type(i, arg.ty(columns))?;
                }
                if matches!(function, TextFn::Contains)
                    && args.iter().all(|arg| arg.ty(columns) == Type::Null)
                {
                    return Err("ambiguous contains overload".into());
                }
            }
            Self::Concat(args) => {
                for arg in args.iter_mut() {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                if args.iter().any(|x| matches!(x.ty(columns), Type::List(..))) {
                    let ty = ListFn::Concat.bind(args, columns)?;
                    *self = Self::ListCall(ListFn::Concat, std::mem::take(args), ty);
                }
            }
            Self::Coalesce(args, ty) => {
                for arg in args.iter_mut() {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                *ty = conditional::result_type(args.iter(), columns)?;
            }
            Self::Regex(call) => {
                call.bind_pattern()?;
                for arg in &mut call.args {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
            }
            Self::Column(qualifier, name) => {
                if let Some(base) = qualifier
                    && base != "alias"
                    && !names
                        .iter()
                        .any(|b| b.table.as_ref() == Some(base) && &b.name == name)
                {
                    *self = Self::StructCall(
                        StructFn::Dot,
                        vec![
                            Self::Column(None, base.clone()),
                            Self::Literal(Value::Text(name.clone())),
                        ],
                        Type::Null,
                    );
                    return self.bind_scope(names, aliases, offset, input_width, columns);
                }
                let slot = if let Some((_, i)) = Binding::lookup(names, qualifier, name)? {
                    i
                } else if qualifier.as_deref().is_none_or(|q| q == "alias") {
                    let mut matches = aliases.iter_mut().filter(|a| a.name == *name);
                    let alias = matches
                        .next()
                        .ok_or_else(|| format!("unknown column {name}"))?;
                    if matches.next().is_some() {
                        return Err(format!("ambiguous alias {name}").into());
                    }
                    alias.used = true;
                    input_width + alias.slot
                } else {
                    return Err(format!("unknown column {name}").into());
                };
                *self = Self::Slot(offset + slot);
            }
            Self::Like(_, args) => {
                for arg in args {
                    arg.bind_scope(names, aliases, offset, input_width, columns)?;
                }
            }
            Self::Neg(x) => {
                x.bind_scope(names, aliases, offset, input_width, columns)?;
                // Only a constant minimum can change the result width at bind time.
                if x.depends_only_on(None)
                    && let Ok(value) = x.eval(&[])
                {
                    let wider = match value {
                        Value::TinyInt(i8::MIN) => Type::SmallInt,
                        Value::SmallInt(i16::MIN) => Type::Int,
                        Value::Int(i32::MIN) => Type::BigInt,
                        Value::BigInt(i64::MIN) => Type::HugeInt,
                        _ => return Ok(()),
                    };
                    **x = Self::Literal(value.cast(wider)?);
                }
            }
            Self::Cast(x, ty, trying) => {
                x.bind_scope(names, aliases, offset, input_width, columns)?;
                if let Type::Union(schema) = ty {
                    let source = x.ty(columns);
                    *self = Self::UnionCast(
                        std::mem::replace(x, Box::new(Self::Literal(Value::Null))),
                        source,
                        schema.clone(),
                        *trying,
                    );
                    return Ok(());
                }
                // Keep explicit INT casts distinct from untyped integer literals.
                if ty.integer()
                    && *ty != Type::Int
                    && let Self::Literal(v) = x.as_ref()
                    && v.ty().integer()
                    && let Ok(value) = v.clone().cast(ty.clone())
                {
                    *self = Self::Literal(value);
                }
            }
            Self::Not(x) | Self::IsNull(x, _) | Self::Abs(x) => {
                x.bind_scope(names, aliases, offset, input_width, columns)?
            }
            Self::Between(args) => {
                for x in args.iter_mut() {
                    x.bind_scope(names, aliases, offset, input_width, columns)?;
                }
                let types = args.each_ref().map(|arg| arg.ty(columns));
                if types
                    .iter()
                    .any(|ty| matches!(ty, Type::BigNum | Type::Decimal(..)))
                    && types
                        .iter()
                        .any(|ty| matches!(ty, Type::Float | Type::Double))
                {
                    let target = if types.contains(&Type::Double) || types.contains(&Type::BigNum) {
                        Type::Double
                    } else {
                        Type::Float
                    };
                    for (arg, ty) in args.iter_mut().zip(types) {
                        if ty.integer()
                            || matches!(
                                ty,
                                Type::BigNum | Type::Decimal(..) | Type::Float | Type::Double
                            )
                        {
                            arg.bind_as_float(target.clone());
                        }
                    }
                }
            }
            Self::Binary(l, op, r) => {
                // Binding can fold an explicit cast into a typed literal.
                let left_literal = matches!(**l, Self::Literal(_));
                let right_literal = matches!(**r, Self::Literal(_));
                l.bind_scope(names, aliases, offset, input_width, columns)?;
                r.bind_scope(names, aliases, offset, input_width, columns)?;
                let (a, b) = (l.ty(columns), r.ty(columns));
                if matches!(a, Type::List(..) | Type::Struct(_))
                    || matches!(b, Type::List(..) | Type::Struct(_))
                {
                    let ty = a.clone().common(b.clone());
                    if *op == Token::Plus && matches!(ty, Type::List(_)) {
                        let Self::Binary(l, _, r) =
                            std::mem::replace(self, Self::Literal(Value::Null))
                        else {
                            unreachable!()
                        };
                        *self = Self::ListCall(ListFn::Pipe, vec![*l, *r], ty);
                        return Ok(());
                    }
                    if ty == Type::Mixed
                        || !matches!(
                            op,
                            Token::Eq
                                | Token::Neq
                                | Token::Lt
                                | Token::Gt
                                | Token::LtEq
                                | Token::GtEq
                        )
                    {
                        return Err("incompatible nested operands".into());
                    }
                    if a != ty {
                        l.coerce(ty.clone())
                    }
                    if b != ty {
                        r.coerce(ty)
                    }
                    return Ok(());
                }
                if a.temporal() || b.temporal() {
                    if matches!(
                        op,
                        Token::Eq | Token::Neq | Token::Gt | Token::Lt | Token::GtEq | Token::LtEq
                    ) {
                        if ![a, b].iter().all(|t| {
                            matches!(t, Type::Null | Type::Date | Type::Timestamp | Type::Text)
                        }) {
                            return Err("incompatible temporal comparison".into());
                        }
                    } else {
                        Date::result_type(a, op, b)?;
                    }
                    return Ok(());
                }
                // A DOUBLE derived column can still contain integer rows.
                // Resolve exact numeric operations by the bound type, not each row.
                let floating = match (l.ty(columns), r.ty(columns)) {
                    (Type::BigNum | Type::Decimal(..), Type::Float | Type::Double) => {
                        Some(r.as_mut())
                    }
                    (Type::Float | Type::Double, Type::BigNum | Type::Decimal(..)) => {
                        Some(l.as_mut())
                    }
                    _ => None,
                };
                if let Some(expr) = floating {
                    expr.bind_as_float(Type::Double);
                    return Ok(());
                }
                // A fitting integer literal takes the other operand's narrow width.
                if matches!(
                    op,
                    Token::Plus | Token::Minus | Token::Mul | Token::Mod | Token::DuckIntDiv
                ) {
                    if left_literal {
                        l.bind_integer_literal(r, columns);
                    }
                    if right_literal {
                        r.bind_integer_literal(l, columns);
                    }
                }
            }
            Self::And(l, r) | Self::Or(l, r) | Self::NullIf(l, r) => {
                l.bind_scope(names, aliases, offset, input_width, columns)?;
                r.bind_scope(names, aliases, offset, input_width, columns)?;
            }
            _ => {}
        }
        Ok(())
    }
    fn bind_as_float(&mut self, target: Type) {
        let input = std::mem::replace(self, Self::Literal(Value::Null));
        *self = Self::Cast(Box::new(input), target, false);
    }
    fn bind_integer_literal(&mut self, other: &Self, columns: &[Type]) {
        let ty = other.ty(columns);
        if let Self::Literal(n) = self
            && n.ty().integer()
            && (matches!(ty, Type::TinyInt | Type::SmallInt) || ty.unsigned())
            && let Ok(value) = n.clone().cast(ty)
        {
            *self = Self::Literal(value);
        }
    }
    fn ty(&self, columns: &[Type]) -> Type {
        match self {
            Self::Column(..) => unreachable!("unbound expression"),
            Self::Case(case) => case.ty.clone(),
            Self::Coalesce(_, ty) => ty.clone(),
            Self::TypeOf(..) => Type::Text,
            Self::StructCall(_, _, ty) | Self::ListCall(_, _, ty) | Self::Numeric(_, _, ty) => {
                ty.clone()
            }
            Self::Calendar(function, _) => function.ty(),
            Self::TextCall(TextFn::Concat, args)
                if args.iter().any(|arg| arg.ty(columns) == Type::Null) =>
            {
                Type::Null
            }
            Self::TextCall(function, _) => function.ty(),
            Self::NullIf(x, _) => x.ty(columns),
            Self::Slot(i) => columns[*i].clone(),
            Self::Variable(slot) | Self::Parameter(slot) => {
                slot.get().expect("parameter bound").0.clone()
            }
            Self::Literal(v) => v.ty(),
            Self::Threads(_) => Type::Int,
            Self::Like(..) => Type::Bool,
            Self::Concat(_) => Type::Text,
            Self::Between(_) | Self::Not(_) | Self::IsNull(..) | Self::And(..) | Self::Or(..) => {
                Type::Bool
            }
            Self::Cast(_, t, _) => t.clone(),
            Self::UnionCast(_, _, schema, _) => Type::Union(schema.clone()),
            Self::Regex(call) => call.ty(),
            Self::Neg(x) | Self::Abs(x) => x.ty(columns),
            Self::Binary(l, op, r) => match op {
                Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq => {
                    Type::Bool
                }
                _ => match (l.ty(columns), r.ty(columns)) {
                    (a, b) if a.temporal() || b.temporal() => {
                        Date::result_type(a, op, b).unwrap_or(Type::Mixed)
                    }
                    (Type::Float, Type::Float) => Type::Float,
                    _ if *op == Token::Div => Type::Double,
                    (a @ Type::Decimal(..), b) | (a, b @ Type::Decimal(..)) => {
                        a.decimal_result(b, Some(op))
                    }
                    (Type::BigNum, t) | (t, Type::BigNum) => Type::BigNum.common(t),
                    (a, b) if a.integer() && b.integer() => a.common(b),
                    (Type::Null, t) | (t, Type::Null) => t,
                    (Type::Mixed, _) | (_, Type::Mixed) => Type::Mixed,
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
            Self::TypeOf(_, ty) => Ok(Value::Text(ty.sql_name()?)),
            Self::StructCall(function, args, ty) => function.eval(args, ty, row),
            Self::ListCall(function, args, ty) => function.eval(args, ty.clone(), row),
            Self::Numeric(function, args, ty) => function.eval(args, ty.clone(), row),
            Self::Calendar(function, args) => function.eval(args, row),
            Self::TextCall(function, args) => function.eval(args, row),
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
                        return value.cast(ty.clone());
                    }
                }
                Ok(Value::Null)
            }
            Self::NullIf(x, y) => {
                let value = x.eval(row)?;
                let other = y.eval(row)?;
                if value.binary(&Token::Eq, &other)? == Value::Bool(true) {
                    Ok(Value::Null)
                } else {
                    Ok(value)
                }
            }
            Self::Slot(i) => Ok(row[*i].clone()),
            Self::Column(_, name) => Err(format!("unbound column {name}").into()),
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
            Self::UnionCast(x, source, schema, trying) => {
                let result = Union::convert(x.eval(row)?, source, schema.clone());
                if *trying {
                    Ok(result.unwrap_or(Value::Null))
                } else {
                    result
                }
            }
            Self::Cast(x, t, true) => x.eval(row)?.try_cast(t.clone()),
            Self::Cast(x, t, false) => x.eval(row)?.cast(t.clone()),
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
    pub fn execute(&mut self, sql: &str) -> std::result::Result<Vec<Output>, String> {
        self.commands(sql)
            .and_then(|stmts| stmts.into_iter().map(|s| self.run(s)).collect())
            .map_err(Error::message)
    }
    /// Enforce the one-statement contract before evaluating a test record.
    pub fn execute_one(&mut self, sql: &str) -> std::result::Result<Output, String> {
        self.execute_one_detailed(sql).map_err(Error::message)
    }

    /// Like execute_one, retaining the origin of numeric execution errors.
    pub fn execute_one_detailed(&mut self, sql: &str) -> Result<Output> {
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

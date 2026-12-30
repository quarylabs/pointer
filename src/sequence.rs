use super::{Catalog, Expr, Parser, Result, Token, Value, query::Statement};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

type Entry = Arc<Mutex<Sequence>>;
pub(super) type Registry = HashMap<String, Entry>;

pub(super) enum Ddl {
    Create {
        name: String,
        sequence: Sequence,
        replace: bool,
        optional: bool,
    },
    Drop {
        name: String,
        optional: bool,
    },
}

pub(super) struct Sequence {
    min: i64,
    max: i64,
    increment: i64,
    cycle: bool,
    counter: Option<i64>,
    last: Option<i64>,
}

impl Sequence {
    fn advance(&mut self, name: &str) -> Result<i64> {
        let ascending = self.increment > 0;
        let exhausted = || {
            let (bound, limit) = if ascending {
                ("maximum", self.max)
            } else {
                ("minimum", self.min)
            };
            format!(
                "Sequence Error: nextval: reached {bound} value of sequence \"{name}\" ({limit})"
            )
        };
        let value = self.counter.ok_or_else(exhausted)?;
        let next = value.checked_add(self.increment);
        // DuckDB needs an out-of-range sentinel; none exists for a full-width sequence.
        if next.is_none() && !self.cycle && self.min == i64::MIN && self.max == i64::MAX {
            return Err(exhausted());
        }
        self.counter = next
            .filter(|n| (self.min..=self.max).contains(n))
            .or_else(|| {
                self.cycle
                    .then_some(if ascending { self.min } else { self.max })
            });
        self.last = Some(value);
        Ok(value)
    }
}

pub(super) struct Call {
    name: String,
    function: &'static str,
    entry: OnceLock<Entry>,
}

impl Call {
    pub(super) fn default_sql(&self, args: &[Expr]) -> Result<String> {
        let name = if self
            .name
            .starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            self.name.clone()
        } else {
            format!("\"{}\"", self.name.replace('"', "\"\""))
        };
        let mut values = vec![Expr::Literal(Value::Text(name)).default_sql()?];
        for arg in args {
            values.push(arg.default_sql()?);
        }
        Ok(format!("{}({})", self.function, values.join(", ")))
    }
    pub(super) fn eval(&self, args: &[Expr], row: &[Value]) -> Result<Value> {
        let set = if let [value, called] = args {
            match (value.eval(row)?, called.eval(row)?) {
                (Value::Null, _) | (_, Value::Null) => return Ok(Value::Null),
                (Value::Int(n), Value::Bool(b)) => Some((i64::from(n), b)),
                (Value::BigInt(n), Value::Bool(b)) => Some((n, b)),
                _ => return Err("expected BIGINT and BOOLEAN for setval".into()),
            }
        } else {
            None
        };
        let mut seq = self.entry.get().ok_or("unbound sequence")?.lock().unwrap();
        if self.function == "currval" {
            return Ok(Value::BigInt(seq.last.ok_or(
                "Sequence Error: currval: sequence is not yet defined in this session",
            )?));
        }
        if let Some((n, called)) = set {
            if !(seq.min..=seq.max).contains(&n) {
                return Err(format!(
                    "Sequence Error: setval: value {n} is out of bounds for sequence {}",
                    self.name
                ));
            }
            seq.counter = Some(n);
            if !called {
                return Ok(Value::BigInt(n));
            }
        }
        seq.advance(&self.name).map(Value::BigInt)
    }
}

impl Parser {
    fn sequence_name(&mut self) -> Result<String> {
        let mut name = self.ident()?;
        if name == "main" && self.eat(Token::Period) {
            name = self.ident()?;
        }
        if name.is_empty() {
            return Err("Zero-length sequence identifier".into());
        }
        Ok(name)
    }

    pub(super) fn sequence_call(&mut self, function: &'static str, depth: u8) -> Result<Expr> {
        let name_expr = self.expr(0, depth + 1)?;
        let name = if matches!(name_expr, Expr::Literal(Value::Null)) {
            None
        } else {
            fn static_text(x: &Expr) -> Option<String> {
                match x {
                    Expr::Literal(Value::Text(s)) => Some(s.clone()),
                    Expr::Cast(inner, super::Type::Text, ..) => static_text(inner),
                    Expr::Concat(args) => args.iter().map(static_text).collect(),
                    _ => None,
                }
            }
            let s = static_text(&name_expr).ok_or("sequence name must be a constant expression")?;
            let tokens = super::Tokenizer::new(&super::DuckDbDialect {}, &s)
                .tokenize()
                .map_err(|e| e.to_string())?;
            let mut parser = Parser {
                tokens: tokens.into_iter(),
                ..Parser::default()
            };
            let name = parser.sequence_name()?;
            if parser.peek() != &Token::EOF {
                return Err("invalid sequence name".into());
            }
            Some(name)
        };
        let mut args = vec![];
        if function == "setval" {
            self.expect(Token::Comma)?;
            args.push(self.expr(0, depth + 1)?);
            args.push(if self.eat(Token::Comma) {
                self.expr(0, depth + 1)?
            } else {
                Expr::Literal(Value::Bool(true))
            });
        }
        self.expect(Token::RParen)?;
        let Some(name) = name else {
            return Ok(Expr::Literal(Value::Null));
        };
        let call = Arc::new(Call {
            name,
            function,
            entry: OnceLock::new(),
        });
        self.sequence_calls.push(call.clone());
        Ok(Expr::Sequence(call, args))
    }

    fn sequence_integer(&mut self) -> Result<i64> {
        let sign = if self.eat(Token::Minus) { "-" } else { "" };
        let Some(Token::Number(n, false)) = self.tokens.next() else {
            return Err("expected sequence integer".into());
        };
        format!("{sign}{n}")
            .parse()
            .map_err(|_| "expected signed 64-bit sequence integer".into())
    }

    pub(super) fn drop_sequence(&mut self) -> Result<Statement> {
        let optional = self.keyword("if");
        if optional {
            self.require("exists")?;
        }
        Ok(Statement::Sequence(Ddl::Drop {
            name: self.sequence_name()?,
            optional,
        }))
    }

    pub(super) fn create_sequence(&mut self, replace: bool) -> Result<Statement> {
        let optional = !replace && self.keyword("if");
        if optional {
            self.require("not")?;
            self.require("exists")?;
        }
        let name = self.sequence_name()?;
        let (mut min, mut max, mut start, mut step, mut cycle) = (None, None, None, None, None);
        while !matches!(self.peek(), Token::SemiColon | Token::EOF) {
            let no = self.keyword("no");
            let duplicate = if self.keyword("cycle") {
                cycle.replace(!no).is_some()
            } else if self.keyword("minvalue") {
                min.replace((!no).then(|| self.sequence_integer()).transpose()?)
                    .is_some()
            } else if self.keyword("maxvalue") {
                max.replace((!no).then(|| self.sequence_integer()).transpose()?)
                    .is_some()
            } else if !no && self.keyword("increment") {
                self.keyword("by");
                step.replace(self.sequence_integer()?).is_some()
            } else if !no && self.keyword("start") {
                self.keyword("with");
                start.replace(self.sequence_integer()?).is_some()
            } else {
                return Err("unknown sequence option".into());
            };
            if duplicate {
                return Err("duplicate sequence option".into());
            }
        }
        let increment = step.unwrap_or(1);
        if increment == 0 {
            return Err("Increment must not be zero".into());
        }
        let min = min
            .flatten()
            .unwrap_or(if increment > 0 { 1 } else { i64::MIN });
        let max = max
            .flatten()
            .unwrap_or(if increment > 0 { i64::MAX } else { -1 });
        if min >= max {
            return Err("MINVALUE must be less than MAXVALUE".into());
        }
        let cycle = cycle.unwrap_or(false);
        let counter = Some(start.unwrap_or(if increment > 0 { min } else { max }))
            .filter(|n| (min..=max).contains(n));
        // A non-cycling START outside the bounds represents an exported exhausted sequence.
        if cycle && counter.is_none() {
            return Err("START outside sequence bounds".into());
        }
        let sequence = Sequence {
            min,
            max,
            increment,
            cycle,
            counter,
            last: None,
        };
        Ok(Statement::Sequence(Ddl::Create {
            name,
            sequence,
            optional,
            replace,
        }))
    }
}

impl Catalog {
    pub(super) fn resolve_sequences(&self, calls: Vec<Arc<Call>>) -> Result<()> {
        for call in calls {
            let entry = self
                .sequences
                .get(&call.name)
                .ok_or_else(|| format!("Catalog Error: Sequence {} does not exist", call.name))?;
            call.entry.get_or_init(|| entry.clone());
        }
        Ok(())
    }

    pub(super) fn sequence_ddl(&mut self, ddl: Ddl) -> Result<()> {
        match ddl {
            Ddl::Create {
                name,
                sequence,
                optional,
                replace,
            } => {
                if self.checkpoint.is_some() {
                    return Err("sequences require an in-memory database".into());
                }
                if self.sequences.contains_key(&name) {
                    if optional {
                        return Ok(());
                    }
                    if !replace {
                        return Err(format!("Catalog Error: Sequence {name} already exists"));
                    }
                    self.check_sequence_dependencies(&name)?;
                }
                self.sequences.insert(name, Arc::new(Mutex::new(sequence)));
            }
            Ddl::Drop { name, optional } => {
                self.check_sequence_dependencies(&name)?;
                if self.sequences.remove(&name).is_none() && !optional {
                    return Err(format!("Catalog Error: Sequence {name} does not exist"));
                }
            }
        }
        Ok(())
    }
}

// DDL replaces identities; counter changes are shared even across rolled-back snapshots.
pub(super) fn publish(base: &Registry, working: Registry, next: &mut Registry) -> Result<()> {
    for (name, old) in base {
        if working
            .get(name)
            .is_some_and(|local| Arc::ptr_eq(local, old))
        {
            continue;
        }
        if !next
            .get(name)
            .is_some_and(|current| Arc::ptr_eq(current, old))
        {
            return Err("transaction conflict: sequence changed".into());
        }
        next.remove(name);
    }
    for (name, entry) in working {
        if base.get(&name).is_some_and(|old| Arc::ptr_eq(old, &entry)) {
            continue;
        }
        if next.insert(name, entry).is_some() {
            return Err("transaction conflict: sequence created".into());
        }
    }
    Ok(())
}

impl Expr {
    pub(super) fn has_sequence(&self) -> bool {
        self.any_sequence(&|_| true)
    }

    pub(super) fn any_sequence(&self, test: &dyn Fn(&Call) -> bool) -> bool {
        match self {
            Self::Sequence(call, args) => test(call) || args.iter().any(|x| x.any_sequence(test)),
            Self::Case(case) => case.any_sequence(test),
            Self::In(p) => p.any_sequence(test),
            Self::Coalesce(args, _) | Self::Concat(args) | Self::Like(_, args) => {
                args.iter().any(|x| x.any_sequence(test))
            }
            Self::Between(args) => args.iter().any(|x| x.any_sequence(test)),
            Self::Regex(call) => call.args.iter().any(|x| x.any_sequence(test)),
            Self::Not(x) | Self::IsNull(x, _) | Self::Neg(x) | Self::Abs(x) | Self::Cast(x, ..) => {
                x.any_sequence(test)
            }
            Self::Binary(l, _, r) | Self::And(l, r) | Self::Or(l, r) | Self::NullIf(l, r) => {
                l.any_sequence(test) || r.any_sequence(test)
            }
            Self::Scalar(_)
            | Self::Variable(_)
            | Self::Parameter(_)
            | Self::Column(..)
            | Self::Slot(_)
            | Self::Threads(_)
            | Self::Literal(_) => false,
        }
    }
}

impl Catalog {
    fn check_sequence_dependencies(&self, name: &str) -> Result<()> {
        if self
            .tables
            .values()
            .flat_map(|t| &t.defaults)
            .any(|x| x.any_sequence(&|call| call.name == name))
        {
            return Err(format!(
                "cannot drop sequence {name}: dependent column default"
            ));
        }
        Ok(())
    }

    pub(super) fn validate_sequence_dependencies(&self) -> Result<()> {
        for table in self.tables.values() {
            for default in &table.defaults {
                if default.any_sequence(&|call| {
                    !self
                        .sequences
                        .get(&call.name)
                        .zip(call.entry.get())
                        .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
                }) {
                    return Err("transaction conflict: sequence dependency changed".into());
                }
            }
        }
        Ok(())
    }
}

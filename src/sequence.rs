use super::{Catalog, Expr, Parser, Result, Token, Value, query::Statement};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, Weak},
};

type Entry = Arc<Mutex<Sequence>>;
pub(super) type Registry = HashMap<String, Entry>;

#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Search,
    Temporary,
    Memory,
}

#[derive(Clone)]
pub(super) struct Name {
    scope: Scope,
    key: String,
}

impl Name {
    fn is_temporary(&self, temporary: &Registry) -> bool {
        match self.scope {
            Scope::Search => temporary.contains_key(&self.key),
            Scope::Temporary => true,
            Scope::Memory => false,
        }
    }
}

pub(super) enum Ddl {
    Create {
        name: Name,
        temporary: bool,
        sequence: Sequence,
        replace: bool,
        optional: bool,
    },
    Drop {
        name: Name,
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

// A shared column default must not keep a connection's private counter alive.
enum Binding {
    Shared(Entry),
    Temporary(Weak<Mutex<Sequence>>),
}

#[derive(Default)]
pub(super) struct Calls {
    pub(super) entries: Vec<Arc<Call>>,
    pub(super) prepared_schema: Option<Arc<()>>,
}

impl Calls {
    pub(super) fn prepare(
        self,
        catalog: &Catalog,
        temporary: &Registry,
    ) -> Result<Option<Arc<()>>> {
        // Only plans depending exclusively on the shared catalog survive temporary DDL.
        let mut shared = true;
        for call in self.entries {
            call.bind(&catalog.sequences, temporary)?;
            shared &= call.shared().is_some();
        }
        Ok(shared.then(|| catalog.schema_version.clone()))
    }
}

pub(super) struct Call {
    name: Name,
    name_sql: String,
    function: &'static str,
    entry: OnceLock<Binding>,
}

impl Call {
    fn bind(&self, shared: &Registry, temporary: &Registry) -> Result<()> {
        let key = &self.name.key;
        let binding = if self.name.is_temporary(temporary) {
            temporary
                .get(key)
                .map(|entry| Binding::Temporary(Arc::downgrade(entry)))
        } else {
            shared.get(key).cloned().map(Binding::Shared)
        }
        .ok_or_else(|| format!("Catalog Error: Sequence {key} does not exist"))?;
        self.entry
            .set(binding)
            .map_err(|_| "sequence already bound".into())
    }

    pub(super) fn rebind(&self, shared: &Registry, temporary: &Registry) -> Result<Arc<Self>> {
        let call = Arc::new(Self {
            name: self.name.clone(),
            name_sql: self.name_sql.clone(),
            function: self.function,
            entry: OnceLock::new(),
        });
        call.bind(shared, temporary)?;
        Ok(call)
    }

    fn shared(&self) -> Option<&Entry> {
        match self.entry.get()? {
            Binding::Shared(entry) => Some(entry),
            Binding::Temporary(_) => None,
        }
    }

    pub(super) fn default_sql(&self, args: &[Expr]) -> Result<String> {
        let key = &self.name.key;
        let name = if key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            key.clone()
        } else {
            format!("\"{}\"", key.replace('"', "\"\""))
        };
        let name = match self.name.scope {
            Scope::Search => name,
            Scope::Temporary => format!("temp.{name}"),
            Scope::Memory => format!("memory.{name}"),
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
        let temporary;
        let entry = match self.entry.get().ok_or("unbound sequence")? {
            Binding::Shared(entry) => entry,
            Binding::Temporary(entry) => {
                temporary = entry.upgrade().ok_or("temporary sequence expired")?;
                &temporary
            }
        };
        let mut seq = entry.lock().unwrap();
        if self.function == "currval" {
            return Ok(Value::BigInt(seq.last.ok_or(
                "Sequence Error: currval: sequence is not yet defined in this session",
            )?));
        }
        if let Some((n, called)) = set {
            if !(seq.min..=seq.max).contains(&n) {
                return Err(format!(
                    "Sequence Error: setval: value {n} is out of bounds for sequence {}",
                    self.name.key
                ));
            }
            seq.counter = Some(n);
            if !called {
                return Ok(Value::BigInt(n));
            }
        }
        seq.advance(&self.name.key).map(Value::BigInt)
    }
}

impl Parser {
    fn sequence_name(&mut self) -> Result<Name> {
        let mut key = self.ident()?;
        let mut scope = Scope::Search;
        if self.eat(Token::Period) {
            scope = match key.as_str() {
                "main" => Scope::Search,
                "temp" => Scope::Temporary,
                "memory" => Scope::Memory,
                _ => return Err("unknown sequence schema".into()),
            };
            key = self.ident()?;
            if scope != Scope::Search && key == "main" && self.eat(Token::Period) {
                key = self.ident()?;
            }
        }
        if key.is_empty() {
            return Err("Zero-length sequence identifier".into());
        }
        Ok(Name { scope, key })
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
            let tokens =
                sqlparser::tokenizer::Tokenizer::new(&sqlparser::dialect::DuckDbDialect {}, &s)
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
            // ORDER BY matches the original argument, not the resolved catalog name.
            name_sql: name_expr.default_sql()?,
            function,
            entry: OnceLock::new(),
        });
        self.sequence_calls.entries.push(call.clone());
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

    pub(super) fn create_sequence(&mut self, replace: bool, temporary: bool) -> Result<Statement> {
        let optional = !replace && self.keyword("if");
        if optional {
            self.require("not")?;
            self.require("exists")?;
        }
        let name = self.sequence_name()?;
        if matches!(
            (temporary, name.scope),
            (true, Scope::Memory) | (false, Scope::Temporary)
        ) {
            return Err("sequence catalog does not match TEMPORARY".into());
        }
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
            temporary,
            sequence,
            optional,
            replace,
        }))
    }
}

impl Catalog {
    // Dependency checks use the original binding, but INSERT resolves defaults
    // against the executing connection, never the table creator's temp catalog.
    pub(super) fn insert_defaults<'a>(
        &self,
        defaults: &'a [Arc<Expr>],
        temporary: &Registry,
    ) -> Result<std::borrow::Cow<'a, [Arc<Expr>]>> {
        let mut bound = std::borrow::Cow::Borrowed(defaults);
        for (i, default) in defaults.iter().enumerate() {
            if default
                .any_sequence(&|call| call.shared().is_none() || call.name.is_temporary(temporary))
            {
                let mut expr = (**default).clone();
                expr.bind_inner(&[], &mut [], 0, 0, &[], Some((&self.sequences, temporary)))?;
                bound.to_mut()[i] = Arc::new(expr);
            }
        }
        Ok(bound)
    }

    pub(super) fn resolve_sequences(&self, temporary: &Registry, calls: Calls) -> Result<()> {
        if calls.entries.is_empty() {
            return Ok(());
        }
        let empty = Registry::new();
        let temporary = if calls
            .prepared_schema
            .is_some_and(|version| Arc::ptr_eq(&version, &self.schema_version))
        {
            &empty
        } else {
            temporary
        };
        for call in calls.entries {
            call.bind(&self.sequences, temporary)?;
        }
        Ok(())
    }

    pub(super) fn sequence_ddl(&mut self, temporary: &mut Registry, ddl: Ddl) -> Result<()> {
        match ddl {
            Ddl::Create {
                name,
                temporary: local,
                sequence,
                optional,
                replace,
            } => {
                if !local && self.checkpoint.is_some() {
                    return Err("sequences require an in-memory database".into());
                }
                let name = name.key;
                let registry = if local {
                    temporary
                } else {
                    &mut self.sequences
                };
                if registry.contains_key(&name) {
                    if optional {
                        return Ok(());
                    }
                    if !replace {
                        return Err(format!("Catalog Error: Sequence {name} already exists"));
                    }
                    if !local {
                        Self::check_sequence_dependencies(self.tables.values(), &name)?;
                    }
                }
                registry.insert(name, Arc::new(Mutex::new(sequence)));
                if !local {
                    self.schema_version = Arc::new(());
                }
            }
            Ddl::Drop { name, optional } => {
                let local = name.is_temporary(temporary);
                let registry = if local {
                    temporary
                } else {
                    Self::check_sequence_dependencies(self.tables.values(), &name.key)?;
                    &mut self.sequences
                };
                let name = name.key;
                if registry.remove(&name).is_some() {
                    if !local {
                        self.schema_version = Arc::new(());
                    }
                } else if !optional {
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
    pub(super) fn nextval_key(&self) -> Option<&str> {
        match self {
            Self::Sequence(call, _) if call.function == "nextval" => Some(&call.name_sql),
            _ => None,
        }
    }

    pub(super) fn has_sequence(&self) -> bool {
        self.any_sequence(&|_| true)
    }

    pub(super) fn any_sequence(&self, test: &dyn Fn(&Call) -> bool) -> bool {
        !self.all_nodes(&|node| !matches!(node, Self::Sequence(call, _) if test(call)))
    }
}

impl Catalog {
    fn check_sequence_dependencies<'a>(
        tables: impl Iterator<Item = &'a Arc<super::StoredTable>>,
        name: &str,
    ) -> Result<()> {
        if tables
            .flat_map(|t| &t.defaults)
            .any(|x| x.any_sequence(&|call| call.name.key == name && call.shared().is_some()))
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
                    call.shared().is_some_and(|entry| {
                        !self
                            .sequences
                            .get(&call.name.key)
                            .is_some_and(|current| Arc::ptr_eq(current, entry))
                    })
                }) {
                    return Err("transaction conflict: sequence dependency changed".into());
                }
            }
        }
        Ok(())
    }
}

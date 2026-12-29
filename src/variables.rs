use super::{
    Expr, Output, Parser, Result, Session, Token, Type, Value,
    query::{NullOrder, Query, Statement},
    transaction::Mode,
};
use std::sync::{Arc, OnceLock};

#[derive(Default)]
pub(super) struct CurrentSettings {
    pub(super) threads: Option<Arc<OnceLock<i32>>>,
    pub(super) immediate: Option<Arc<OnceLock<Mode>>>,
}

impl CurrentSettings {
    pub(super) fn resolve(self, session: &Session) {
        if let Some(value) = self.threads {
            value.get_or_init(|| session.committed.lock().unwrap().threads.count());
        }
        if let Some(value) = self.immediate {
            value.get_or_init(|| {
                session
                    .immediate_override
                    .unwrap_or_else(|| session.committed.lock().unwrap().transaction_mode)
            });
        }
    }
}

pub(super) enum Action {
    ImmediateMode { session: bool, value: Option<Expr> },
    Statement(Statement),
    NullOrder(NullOrder),
    Reset(String),
    Set(String, Expr),
    SetQuery(String, Query),
}

impl Action {
    pub(super) fn needs_snapshot(&self) -> bool {
        match self {
            Self::Statement(Statement::Read(query)) | Self::SetQuery(_, query) => {
                query.needs_snapshot()
            }
            Self::ImmediateMode { value, .. } | Self::Statement(Statement::Threads(value)) => {
                value.as_ref().is_some_and(Expr::needs_snapshot)
            }
            Self::Statement(_) => true,
            Self::Set(_, expr) => expr.needs_snapshot(),
            Self::Reset(_) | Self::NullOrder(_) => false,
        }
    }
}

// A batch parses up front. Resolve names in expression order at statement
// start so nested calls and assignments see the previous statement's values.
pub(super) struct Lookup {
    name: Expr,
    required: bool,
    value: Arc<OnceLock<(Type, Value)>>,
}

impl Lookup {
    pub(super) fn needs_snapshot(&self) -> bool {
        // getvariable() resolves a catalog function; a $name parameter does not.
        !self.required
    }
}

impl Parser {
    pub(super) fn lookup(&mut self, name: Expr, required: bool) -> Expr {
        let value = Arc::new(OnceLock::new());
        self.lookups.push(Lookup {
            name,
            required,
            value: value.clone(),
        });
        Expr::Variable(value)
    }

    fn parameter(&mut self) -> Option<String> {
        let Token::Placeholder(token) = self.peek() else {
            return None;
        };
        let name = token.strip_prefix('$')?;
        if !name.starts_with(|c: char| c.is_alphabetic() || c == '_') {
            return None;
        }
        let name = name.to_ascii_lowercase();
        self.tokens.next();
        Some(name)
    }

    // SET (unlike :=) treats a standalone identifier as text.
    fn setting_text(&mut self) -> Option<String> {
        if ["true", "false", "null"]
            .iter()
            .any(|k| self.keyword_at(0, k))
        {
            return None;
        }
        let mut words = vec![];
        let mut tokens = self.tokens.as_slice().iter();
        loop {
            let Token::Word(word) = tokens.next()? else {
                return None;
            };
            words.push(word.value.as_str());
            match tokens.next() {
                None | Some(Token::SemiColon) => break,
                Some(Token::Period) => (),
                _ => return None,
            }
        }
        let text = words.join(".");
        self.tokens.nth(2 * words.len() - 2);
        Some(text)
    }

    fn keyword_at(&self, offset: usize, keyword: &str) -> bool {
        matches!(self.tokens.as_slice().get(offset), Some(Token::Word(w))
            if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(keyword))
    }

    fn setting(&mut self, reset: bool, pragma: bool) -> Result<Action> {
        let global = !pragma && self.keyword("global");
        let session = !pragma && !global && self.keyword("session");
        let name = self.ident()?;
        let null_order = matches!(name.as_str(), "default_null_order" | "null_order");
        let immediate = name == "immediate_transaction_mode";
        if null_order {
            if global {
                return Err("global null order is not supported".into());
            }
        } else if !immediate {
            super::threads::check_name(&name)?;
            if session {
                return Err("threads is a global setting".into());
            }
        }
        if !reset && (pragma || !self.keyword("to")) {
            self.expect(Token::Eq)?;
        }
        let default = reset || (!pragma && self.keyword("default"));
        if null_order {
            let order = if default {
                NullOrder::default()
            } else {
                match self.tokens.next() {
                    Some(Token::SingleQuotedString(s)) => NullOrder::parse(&s)?,
                    Some(Token::Word(w)) => NullOrder::parse(&w.value)?,
                    _ => return Err("expected null order".into()),
                }
            };
            return Ok(Action::NullOrder(order));
        }
        let value = if default {
            None
        } else if immediate && let Some(text) = self.setting_text() {
            Some(Expr::Literal(Value::Text(text)))
        } else {
            Some(self.expr(0, 0)?)
        };
        if immediate {
            return Ok(Action::ImmediateMode { session, value });
        }
        Ok(Action::Statement(Statement::Threads(value)))
    }

    pub(super) fn action(&mut self) -> Result<Action> {
        let variable = self.keyword_at(1, "variable");
        let name = if let Some(name) = self.parameter() {
            self.expect(Token::Assignment)?;
            name
        } else if variable && self.keyword("reset") {
            self.require("variable")?;
            return Ok(Action::Reset(self.ident()?));
        } else if variable && self.keyword("set") {
            self.require("variable")?;
            let name = self.ident()?;
            if !self.keyword("to") {
                self.expect(Token::Eq)?;
            }
            if self.keyword("default") {
                return Ok(Action::Reset(name));
            }
            if let Some(text) = self.setting_text() {
                return Ok(Action::Set(name, Expr::Literal(Value::Text(text))));
            }
            name
        } else if self.keyword("set") {
            return self.setting(false, false);
        } else if self.keyword("reset") {
            return self.setting(true, false);
        } else if self.keyword("pragma") {
            return self.setting(false, true);
        } else {
            return self.statement().map(Action::Statement);
        };
        if self.peek() == &Token::LParen
            && (self.keyword_at(1, "select")
                || self.keyword_at(1, "values")
                || self.keyword_at(1, "from"))
        {
            self.tokens.next();
            let query = self.query(0)?;
            self.expect(Token::RParen)?;
            return Ok(Action::SetQuery(name, query));
        }
        Ok(Action::Set(name, self.expr(0, 0)?))
    }
}

impl Session {
    pub(super) fn resolve_variables(&self, lookups: Vec<Lookup>) -> Result<()> {
        for mut lookup in lookups {
            let value = match lookup.name.eval_constant()? {
                Value::Text(name) => match self.variables.get(&name.to_ascii_lowercase()) {
                    Some(value) => value.clone(),
                    None if lookup.required => {
                        return Err(format!("Values were not provided for parameter {name}"));
                    }
                    None => (Type::Null, Value::Null),
                },
                Value::Null => (Type::Null, Value::Null),
                _ => return Err("getvariable requires a constant VARCHAR name".into()),
            };
            lookup.value.get_or_init(|| value);
        }
        Ok(())
    }

    pub(super) fn execute_action(
        &mut self,
        action: Action,
        lookups: Vec<Lookup>,
    ) -> Result<Output> {
        self.resolve_variables(lookups)?;
        match action {
            Action::ImmediateMode { session, value } => {
                let mode = value.map(Mode::parse).transpose()?;
                if session {
                    self.immediate_override = mode;
                } else {
                    // Like other settings this is not rolled back with table edits.
                    self.committed.lock().unwrap().transaction_mode = mode.unwrap_or_default();
                }
            }
            Action::NullOrder(order) => self.default_null_order = order,
            Action::Statement(stmt) => {
                return self
                    .with_catalog(matches!(stmt, Statement::Read(_)), |catalog, pending| {
                        catalog.run(stmt, pending)
                    });
            }
            Action::Reset(name) => {
                self.variables.remove(&name);
            }
            Action::Set(name, mut expr) => {
                let value = expr.eval_constant()?;
                self.variables.insert(name, (expr.ty(&[]), value));
            }
            Action::SetQuery(name, query) => {
                let mut table = self.with_catalog(true, |catalog, _| catalog.query(query))?;
                let mut output = table.data;
                if table.types.len() != 1 || output.rows.len() > 1 {
                    return Err("SET VARIABLE requires a single value".into());
                }
                let value = output
                    .rows
                    .pop()
                    .and_then(|mut row| row.pop())
                    .unwrap_or(Value::Null);
                self.variables.insert(name, (table.types.remove(0), value));
            }
        }
        Ok(Output::default())
    }
}

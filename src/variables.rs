use super::{
    Expr, Output, Parser, Result, Session, Token, Type, Value,
    query::{NullOrder, Query, Statement},
};
use std::sync::{Arc, OnceLock};

pub(super) enum Action {
    Statement(Statement),
    Order {
        session: bool,
        direction: bool,
        value: Option<Expr>,
    },
    Reset(String),
    Set(String, Expr),
    SetQuery(String, Query),
}

enum OrderSetting {
    Direction(Option<bool>),
    Nulls(Option<NullOrder>),
}

fn parse_direction(value: &str) -> Result<bool> {
    let value = value.to_ascii_lowercase();
    match value.as_str() {
        "asc" | "ascending" => Ok(false),
        "desc" | "descending" => Ok(true),
        _ => Err(format!(
            "Unrecognized parameter for option DEFAULT_ORDER \"{value}\". Expected ASC or DESC."
        )),
    }
}

impl OrderSetting {
    fn apply(self, defaults: &mut super::query::OrderDefaults) {
        match self {
            Self::Direction(value) => defaults.descending = value,
            Self::Nulls(value) => defaults.null_order = value,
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

impl Parser {
    pub(super) fn lookup(&mut self, name: Expr, required: bool) -> Expr {
        if let Some(params) = &mut self.parameters {
            params.rebind_on_execute = true;
        }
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
        let direction = name == "default_order";
        if !null_order && !direction {
            super::threads::check_name(&name)?;
            if session {
                return Err("threads is a global setting".into());
            }
        }
        if !reset && (pragma || !self.keyword("to")) {
            self.expect(Token::Eq)?;
        }
        let default = reset || (!pragma && self.keyword("default"));
        if null_order || direction {
            let value = if default {
                None
            } else {
                if direction && (self.keyword_at(0, "asc") || self.keyword_at(0, "desc")) {
                    return Err("expected quoted ASC or DESC".into());
                }
                Some(if let Some(text) = self.setting_text() {
                    Expr::Literal(Value::Text(text))
                } else {
                    self.expr(0, 0)?
                })
            };
            return Ok(Action::Order {
                session,
                direction,
                value,
            });
        }
        let value = if default {
            None
        } else {
            Some(self.expr(0, 0)?)
        };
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
            Action::Order {
                session,
                direction,
                value,
            } => {
                let value = value.map(|mut expr| expr.eval_constant()).transpose()?;
                let text = match &value {
                    None => None,
                    Some(Value::Text(s)) => Some(s.as_str()),
                    _ => return Err("expected VARCHAR order setting".into()),
                };
                let setting = if direction {
                    OrderSetting::Direction(text.map(parse_direction).transpose()?)
                } else {
                    OrderSetting::Nulls(text.map(NullOrder::parse).transpose()?)
                };
                if session {
                    setting.apply(&mut self.order_defaults);
                } else {
                    setting.apply(&mut self.committed.lock().unwrap().order_defaults);
                }
            }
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

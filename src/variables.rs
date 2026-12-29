use super::prepared::Slot;
use super::{
    Expr, Output, Parser, Result, Session, Token, Type, Value,
    query::{NullOrder, Query, Statement},
};
use crate::search_path::Setting;

pub(super) enum Action {
    Statement(Statement),
    NullOrder(NullOrder),
    Path(Setting, Option<Expr>),
    Reset(String),
    Set(String, Expr),
    SetQuery(String, Query),
}

// A batch parses up front. Resolve names in expression order at statement
// start so nested calls and assignments see the previous statement's values.
pub(super) enum Lookup {
    CurrentDatabase(Slot),
    Schema(Option<Setting>, Slot),
    Variable {
        name: Expr,
        required: bool,
        value: Slot,
    },
}

impl Parser {
    pub(super) fn schema_lookup(&mut self, setting: Option<Setting>) -> Expr {
        let value = Slot::default();
        self.lookups.push(Lookup::Schema(setting, value.clone()));
        Expr::Variable(value)
    }

    pub(super) fn lookup(&mut self, name: Expr, required: bool) -> Expr {
        let value = Slot::default();
        self.lookups.push(Lookup::Variable {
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
        if let Some(setting) = Setting::parse(&name) {
            if global {
                return Err(format!("{name} is a session setting"));
            }
            if !reset
                && !self.keyword("to")
                && !(setting == Setting::Schema
                    && matches!(self.peek(), Token::SingleQuotedString(_)))
            {
                self.expect(Token::Eq)?;
            }
            let expr = if reset || self.keyword("default") {
                None
            } else if let Some(text) = self.setting_text() {
                Some(Expr::Literal(Value::Text(text)))
            } else {
                Some(self.expr(0, 0)?)
            };
            return Ok(Action::Path(setting, expr));
        }
        let null_order = matches!(name.as_str(), "default_null_order" | "null_order");
        if null_order {
            if global {
                return Err("global null order is not supported".into());
            }
        } else {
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
        for lookup in lookups {
            let (mut name, required, slot) = match lookup {
                Lookup::Schema(setting, slot) => {
                    let value = setting.map_or_else(
                        || self.current_schema().to_owned(),
                        |setting| self.path_setting(setting),
                    );
                    slot.get_or_init(|| (Type::Text, Value::Text(value)));
                    continue;
                }
                Lookup::CurrentDatabase(slot) => {
                    slot.get_or_init(|| (Type::Text, Value::Text(self.current_database())));
                    continue;
                }
                Lookup::Variable {
                    name,
                    required,
                    value,
                } => (name, required, value),
            };
            let value = match name.eval_constant()? {
                Value::Text(name) => match self.variables.get(&name.to_ascii_lowercase()) {
                    Some(value) => value.clone(),
                    None if required => {
                        return Err(format!("Values were not provided for parameter {name}"));
                    }
                    None => (Type::Null, Value::Null),
                },
                Value::Null => (Type::Null, Value::Null),
                _ => return Err("getvariable requires a constant VARCHAR name".into()),
            };
            slot.get_or_init(|| value);
        }
        Ok(())
    }

    pub(super) fn execute_action(
        &mut self,
        action: Action,
        lookups: Vec<Lookup>,
        prefixes: Vec<super::attachment::Prefix>,
    ) -> Result<Output> {
        self.resolve_variables(lookups)?;
        match action {
            Action::Path(setting, expr) => {
                let text = match expr {
                    None => None,
                    Some(mut e) => match e.eval_constant()? {
                        Value::Text(text) => Some(text),
                        _ => return Err("expected a schema path string".into()),
                    },
                };
                self.set_path(text, setting)?;
            }
            Action::NullOrder(order) => self.default_null_order = order,
            Action::Statement(stmt) => return self.run_statement(stmt, prefixes),
            Action::Reset(name) => {
                self.variables.remove(&name);
            }
            Action::Set(name, mut expr) => {
                let value = expr.eval_constant()?;
                self.variables.insert(name, (expr.ty(&[]), value));
            }
            Action::SetQuery(name, query) => {
                let scope = self.resolve_catalogs(prefixes, None, None, false, false)?;
                let mut table =
                    self.with_catalog(true, scope, |catalog, _| catalog.query(query))?;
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

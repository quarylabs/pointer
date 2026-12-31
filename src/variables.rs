use super::{
    Expr, Output, Parser, Result, Session, Token, Type, Value,
    prepared::{Binding, InputType, Slot},
    query::{NullOrder, Query, Statement},
    threads::Setting,
};

pub(super) type Variables = std::collections::HashMap<String, Slot>;

pub(super) enum Action {
    Statement(Statement),
    PreserveInsertionOrder(bool, Option<Expr>),
    NullOrder(NullOrder),
    IntegerDivision(Scope, Option<Expr>),
    Reset(String),
    Set(String, Expr),
    SetQuery(String, Query),
}

// A batch parses up front. Resolve names in expression order at statement
// start so nested calls and assignments see the previous statement's values.
#[derive(Default)]
pub(super) struct Lookups {
    pub(super) division: Option<Slot>,
    pub(super) variables: Vec<Lookup>,
}

impl Lookups {
    pub(super) fn bind_division(&self, mode: impl FnOnce() -> DivisionMode) {
        if let Some(slot) = &self.division
            && slot.get().is_none()
        {
            let value = match mode() {
                DivisionMode::Floating => Value::Bool(false),
                DivisionMode::Integer => Value::Bool(true),
                DivisionMode::Null => Value::Null,
            };
            slot.bind((Type::Bool, value));
        }
    }

    pub(super) fn division_slot(&mut self) -> Slot {
        self.division.get_or_insert_default().clone()
    }
}

pub(super) enum Scope {
    Global,
    Session,
}

#[derive(Clone, Copy, Default)]
pub(super) enum DivisionMode {
    #[default]
    Floating,
    Integer,
    Null,
}

impl DivisionMode {
    fn parse(value: Value) -> Result<Self> {
        let enabled = match value {
            Value::Null => return Ok(Self::Null),
            Value::Bool(b) => b,
            Value::Text(s) => match s.to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" | "on" => true,
                "false" | "f" | "0" | "no" | "off" => false,
                _ => return Err("expected boolean integer_division".into()),
            },
            n => n.real()? != 0.0,
        };
        Ok(if enabled {
            Self::Integer
        } else {
            Self::Floating
        })
    }
}

pub(super) struct Lookup {
    name: Expr,
    required: bool,
    pub(super) value: Slot,
}

impl Parser {
    pub(super) fn lookup(&mut self, name: Expr, required: bool) -> Expr {
        let value = Slot::default();
        self.lookups.variables.push(Lookup {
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
        if null_order && global {
            return Err("global null order is not supported".into());
        }
        if !reset && (pragma || !self.keyword("to")) {
            self.expect(Token::Eq)?;
        }
        let default = reset || (!pragma && self.keyword("default"));
        if name == "integer_division" {
            let scope = if global {
                Scope::Global
            } else {
                Scope::Session
            };
            let value = if default {
                None
            } else if let Some(text) = self.setting_text() {
                Some(Expr::Literal(Value::Text(text)))
            } else {
                Some(self.expr(0, 0)?)
            };
            return Ok(Action::IntegerDivision(scope, value));
        }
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
        let setting = Setting::parse(&name)?;
        let value = if default {
            None
        } else {
            Some(self.expr(0, 0)?)
        };
        match setting {
            Setting::Threads if session => Err("threads is a global setting".into()),
            Setting::Threads => Ok(Action::Statement(Statement::Threads(value))),
            Setting::PreserveInsertionOrder => Ok(Action::PreserveInsertionOrder(session, value)),
        }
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
    pub(super) fn division_mode(&self) -> DivisionMode {
        self.integer_division
            .unwrap_or_else(|| *self.global_integer_division.lock().unwrap())
    }

    fn resolve(variables: &Variables, lookups: &mut [Lookup]) -> Result<()> {
        for lookup in lookups {
            let value = match lookup.name.eval_constant()? {
                Value::Text(name) => match variables.get(&name.to_ascii_lowercase()) {
                    Some(value) => value.get().expect("assigned variable").clone(),
                    None if lookup.required => {
                        return Err(format!("Values were not provided for parameter {name}"));
                    }
                    None => (Type::Null, Value::Null),
                },
                Value::Null => (Type::Null, Value::Null),
                _ => return Err("getvariable requires a constant VARCHAR name".into()),
            };
            lookup.value.bind(value);
        }
        Ok(())
    }

    pub(super) fn resolve_variables(&self, mut lookups: Lookups) -> Result<Lookups> {
        lookups.bind_division(|| self.division_mode());
        Self::resolve(&self.variables, &mut lookups.variables)?;
        Ok(lookups)
    }

    pub(super) fn execute_action(
        &mut self,
        action: Action,
        mut lookups: Lookups,
        bound: Option<&super::prepared::BoundReturning>,
    ) -> Result<Output> {
        if let Action::Statement(stmt) = action {
            let mode = lookups.division.as_ref().map(|_| self.division_mode());
            return self.with_catalog(
                matches!(stmt, Statement::Read(_)),
                |catalog, pending, variables| {
                    // Check the version under the same lock as the insert.
                    if let Some(bound) = bound {
                        bound.reuse(catalog, &mut lookups);
                    }
                    if let Some(mode) = mode {
                        lookups.bind_division(|| mode);
                    }
                    Self::resolve(variables, &mut lookups.variables)?;
                    catalog.run(stmt, pending)
                },
            );
        }
        self.resolve_variables(lookups)?;
        match action {
            Action::PreserveInsertionOrder(session, value) => {
                let order = value.map(super::threads::boolean).transpose()?;
                if session {
                    self.session_order = order;
                } else {
                    self.committed.lock().unwrap().threads.set_order(order);
                }
            }
            Action::IntegerDivision(scope, mut value) => {
                let mode = value
                    .as_mut()
                    .map(|x| DivisionMode::parse(x.eval_constant()?))
                    .transpose()?;
                match scope {
                    Scope::Session => self.integer_division = mode,
                    Scope::Global => {
                        *self.global_integer_division.lock().unwrap() = mode.unwrap_or_default()
                    }
                }
            }
            Action::NullOrder(order) => self.default_null_order = order,
            Action::Statement(_) => unreachable!(),
            Action::Reset(name) => {
                self.variables.remove(&name);
            }
            Action::Set(name, mut expr) => {
                let value = expr.eval_constant()?;
                let ty = expr.ty(&[]);
                self.variables
                    .insert(name, Binding::variable(ty, value, InputType::of(&expr, ty)));
            }
            Action::SetQuery(name, query) => {
                let signature = query.scalar_input();
                let mut table = self.with_catalog(true, |catalog, _, _| catalog.query(query))?;
                let mut output = table.data;
                if table.types.len() != 1 || output.rows.len() > 1 {
                    return Err("SET VARIABLE requires a single value".into());
                }
                let value = output
                    .rows
                    .pop()
                    .and_then(|mut row| row.pop())
                    .unwrap_or(Value::Null);
                let ty = table.types.remove(0);
                self.variables.insert(
                    name,
                    Binding::variable(
                        ty,
                        value,
                        match (ty, signature) {
                            (Type::Double, Some(input)) => input,
                            _ => InputType::Native(ty),
                        },
                    ),
                );
            }
        }
        Ok(Output::default())
    }
}

use super::variables::Lookups;
use super::{Command, Expr, Output, Parser, Result, Session, Token, Type, Value};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

pub(super) type Slot = Arc<OnceLock<(Type, Value)>>;

#[derive(Default)]
pub(super) struct Parameters {
    pub(super) highest_position: usize,
    positional: bool,
    slots: HashMap<String, Slot>,
    occurrences: usize,
    casts: Vec<(Slot, Type)>,
}

pub(super) enum Action {
    Prepare(String, Template, super::sequence::Calls),
    Execute(
        String,
        Vec<(Option<String>, Expr)>,
        Option<super::Settings>,
        Lookups,
    ),
    Deallocate(String),
}

pub(super) struct Template {
    tokens: Vec<Token>,
    integer_division: Option<bool>,
    sequence_schema: Option<Arc<()>>,
}

impl Parameters {
    fn named(&self) -> bool {
        !self.positional
    }
}

impl Template {
    // Binding consumes the AST. Rebuild it from validated tokens, with fresh
    // parameter slots and statement-local settings, never from argument text.
    fn instantiate(
        &self,
        settings: Option<super::Settings>,
        random: super::random::Connection,
    ) -> Result<(Command, Parameters)> {
        let mut parser = Parser {
            random,
            tokens: self.tokens.clone().into_iter(),
            prepared_division: self.integer_division,
            settings,
            parameters: Some(Parameters::default()),
            ..Default::default()
        };
        let command = parser.sql_command()?;
        parser.expect(Token::EOF)?;
        Ok((
            parser.bind_error.map_or(command, Command::BindError),
            parser.parameters.unwrap(),
        ))
    }
}

impl Parser {
    pub(super) fn cast_expr(&mut self, expr: Expr, ty: Type) -> Expr {
        if let (Some(params), Expr::Parameter(slot)) = (&mut self.parameters, &expr) {
            params.casts.push((slot.clone(), ty));
        }
        Expr::Cast(Box::new(expr), ty)
    }

    pub(super) fn placeholder(&mut self, key: &str) -> Result<Expr> {
        let suffix = &key[1..];
        let named = suffix.starts_with(|c: char| c.is_alphabetic() || c == '_');
        if named && self.parameters.is_none() {
            return Ok(self.lookup(Expr::Literal(Value::Text(suffix.to_owned())), true));
        }
        let params = self
            .parameters
            .as_mut()
            .ok_or("parameter outside PREPARE")?;
        if !params.slots.is_empty() && params.named() != named {
            return Err("cannot mix named and positional parameters".into());
        }
        let name = if named {
            suffix.to_ascii_lowercase()
        } else {
            let position = if key == "?" {
                params
                    .highest_position
                    .checked_add(1)
                    .ok_or("parameter index overflow")?
            } else {
                suffix
                    .parse::<std::num::NonZeroUsize>()
                    .map_err(|_| "invalid parameter index")?
                    .get()
            };
            params.positional = true;
            params.highest_position = params.highest_position.max(position);
            position.to_string()
        };
        params.occurrences += 1;
        Ok(Expr::Parameter(
            params.slots.entry(name).or_default().clone(),
        ))
    }

    pub(super) fn prepared_action(&mut self) -> Result<Option<Action>> {
        if self.keyword("prepare") {
            let name = self.ident()?;
            self.require("as")?;
            if !matches!(self.peek(), Token::Word(w) if w.quote_style.is_none() &&
                matches!(w.value.to_ascii_lowercase().as_str(), "select" | "from" | "values" | "insert" | "update" | "delete"))
            {
                return Err("expected query or data modification after AS".into());
            }
            let len = self
                .tokens
                .as_slice()
                .iter()
                .take_while(|t| **t != Token::SemiColon)
                .count();
            let template = Template {
                tokens: self.tokens.by_ref().take(len).collect(),
                integer_division: None,
                sequence_schema: None,
            };
            let calls = match template.instantiate(None, self.random.clone())?.0 {
                Command::Sql(.., calls) => calls,
                Command::BindError(message) => {
                    self.bind_error = Some(message);
                    Default::default()
                }
                _ => unreachable!(),
            };
            return Ok(Some(Action::Prepare(name, template, calls)));
        }
        if self.keyword("deallocate") {
            self.keyword("prepare");
            return Ok(Some(Action::Deallocate(self.ident()?)));
        }
        if !self.keyword("execute") {
            return Ok(None);
        }
        let name = self.ident()?;
        let mut args = vec![];
        if self.eat(Token::LParen) && !self.eat(Token::RParen) {
            loop {
                let key = if self.tokens.as_slice().get(1) == Some(&Token::Assignment) {
                    let key = self.ident()?;
                    self.expect(Token::Assignment)?;
                    Some(key)
                } else {
                    None
                };
                args.push((key, self.expr(0, 0)?));
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        }
        if !self.sequence_calls.entries.is_empty() {
            return Err("sequence calls in EXECUTE arguments are not supported".into());
        }
        Ok(Some(Action::Execute(
            name,
            args,
            self.settings.take(),
            std::mem::take(&mut self.lookups),
        )))
    }
}

impl Session {
    pub(super) fn run_prepared(&mut self, action: Action) -> Result<Output> {
        match action {
            Action::Prepare(name, mut template, mut calls) => {
                // Rebuilding the AST must not reinterpret operators under EXECUTE's settings.
                template.integer_division = Some(matches!(
                    self.division_mode(),
                    super::variables::DivisionMode::Integer
                ));
                if template.tokens.contains(&Token::Div)
                    && let Command::Sql(.., resolved) =
                        template.instantiate(None, self.random.clone())?.0
                {
                    calls = resolved;
                }
                if !calls.entries.is_empty() {
                    template.sequence_schema = self
                        .with_catalog(false, |catalog, temporary, _| {
                            calls.prepare(catalog, temporary)
                        })?;
                }
                self.prepared.insert(name, template);
            }
            Action::Deallocate(name) => {
                self.prepared.remove(&name);
            }
            Action::Execute(name, args, settings, lookups) => {
                let template = self
                    .prepared
                    .get(&name)
                    .ok_or("unknown prepared statement")?;
                let (mut command, mut params) =
                    template.instantiate(settings.clone(), self.random.clone())?;
                let schema = template.sequence_schema.clone();
                if !params.named() && args.len() != params.slots.len() {
                    return Err("parameter count mismatch".into());
                }
                if let Some(value) = settings {
                    self.init_settings(&value);
                }
                self.resolve_variables(lookups)?;
                for (index, (key, mut expr)) in args.into_iter().enumerate() {
                    if key.is_some() != params.named() {
                        return Err("expected matching parameter style".into());
                    }
                    let key = key.unwrap_or_else(|| (index + 1).to_string());
                    let slot = params
                        .slots
                        .remove(&key)
                        .ok_or("unknown or duplicate parameter")?;
                    let value = expr.eval_constant()?;
                    slot.get_or_init(|| (expr.ty(&[]), value));
                }
                for (name, slot) in params.slots {
                    let value = self
                        .variables
                        .get(&name)
                        .ok_or_else(|| format!("Values were not provided for parameter {name}"))?;
                    slot.get_or_init(|| value.clone());
                }
                // Untyped or mismatched arguments require a fresh binding at EXECUTE.
                if schema.is_some()
                    && params.occurrences == params.casts.len()
                    && params
                        .casts
                        .iter()
                        .all(|(slot, ty)| slot.get().is_some_and(|v| v.0 == *ty))
                    && let Command::Sql(.., calls) = &mut command
                {
                    calls.prepared_schema = schema;
                }
                return self.run(command);
            }
        }
        Ok(Output::default())
    }
}

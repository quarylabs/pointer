use super::query::{Returning, Statement};
use super::variables::{Action as SqlAction, Lookup};
use super::{Command, Expr, Output, Parser, Result, Session, Token, Type, Value};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

pub(super) type Slot = Arc<OnceLock<(Type, Value)>>;

#[derive(Default)]
pub(super) struct Parameters {
    pub(super) returning_lookup_start: usize,
    pub(super) returning_parameter: bool,
    highest_position: usize,
    slots: HashMap<String, Slot>,
}

pub(super) struct InsertReturning {
    table: String,
    alias: Option<String>,
    items: Vec<Returning>,
    has_parameter: bool,
    threads: Option<Arc<OnceLock<i32>>>,
    lookups: Vec<Lookup>,
}

pub(super) enum Action {
    Prepare(String, Template, Option<Box<InsertReturning>>),
    Execute(
        String,
        Vec<(Option<String>, Expr)>,
        Option<Arc<OnceLock<i32>>>,
        Vec<Lookup>,
    ),
    Deallocate(String),
}

pub(super) struct Template(Vec<Token>);

impl Parameters {
    fn named(&self) -> bool {
        self.highest_position == 0
    }
}

impl Template {
    // Binding consumes the AST. Rebuild it from validated tokens, with fresh
    // parameter slots and statement-local settings, never from argument text.
    fn instantiate(&self) -> Result<(Command, Parameters)> {
        let mut parser = Parser {
            tokens: self.0.clone().into_iter(),
            parameters: Some(Parameters::default()),
            ..Default::default()
        };
        let command = parser.sql_command()?;
        parser.expect(Token::EOF)?;
        Ok((command, parser.parameters.unwrap()))
    }
}

impl Parser {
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
            params.highest_position = params.highest_position.max(position);
            position.to_string()
        };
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
            let template = Template(self.tokens.by_ref().take(len).collect());
            let (command, params) = template.instantiate()?;
            let returning = match command {
                Command::Sql(
                    SqlAction::Statement(Statement::Insert(table, _, _, alias, _, items)),
                    threads,
                    _,
                    mut lookups,
                ) if !items.is_empty() => {
                    Some(Box::new(InsertReturning {
                        threads,
                        // Source and conflict lookups can still depend on EXECUTE arguments.
                        lookups: lookups.split_off(params.returning_lookup_start),
                        table,
                        alias,
                        items,
                        has_parameter: params.returning_parameter,
                    }))
                }
                _ => None,
            };
            return Ok(Some(Action::Prepare(name, template, returning)));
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
        Ok(Some(Action::Execute(
            name,
            args,
            self.current_threads.take(),
            std::mem::take(&mut self.lookups),
        )))
    }
}

impl Session {
    pub(super) fn run_prepared(&mut self, action: Action) -> Result<Output> {
        match action {
            Action::Prepare(name, template, returning) => {
                if let Some(insert) = returning {
                    let insert = *insert;
                    if insert.has_parameter {
                        return Err("Unexpected prepared parameter. This type of statement can't be prepared!".into());
                    }
                    if let Some(value) = insert.threads {
                        value.get_or_init(|| self.committed.lock().unwrap().threads.count());
                    }
                    self.resolve_variables(insert.lookups)?;
                    self.with_catalog(true, |catalog, _| {
                        let table = catalog
                            .tables
                            .get(&insert.table)
                            .ok_or_else(|| format!("unknown table {}", insert.table))?;
                        table.bind_returning(
                            insert.alias.as_deref().unwrap_or(&insert.table),
                            insert.items,
                        )
                    })?;
                }
                self.prepared.insert(name, template);
            }
            Action::Deallocate(name) => {
                self.prepared.remove(&name);
            }
            Action::Execute(name, args, threads, lookups) => {
                let template = self
                    .prepared
                    .get(&name)
                    .ok_or("unknown prepared statement")?;
                let (command, mut params) = template.instantiate()?;
                if !params.named() && args.len() != params.slots.len() {
                    return Err("parameter count mismatch".into());
                }
                if let Some(value) = threads {
                    value.get_or_init(|| self.committed.lock().unwrap().threads.count());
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
                return self.run(command);
            }
        }
        Ok(Output::default())
    }
}

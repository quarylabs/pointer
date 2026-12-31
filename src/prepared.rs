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
}

pub(super) enum Action {
    Prepare(String, Template),
    Execute(
        String,
        Vec<(Option<String>, Expr)>,
        Option<Arc<OnceLock<i32>>>,
        Lookups,
        super::enums::References,
    ),
    Deallocate(String),
}

pub(super) struct Template {
    tokens: Vec<Token>,
    integer_division: Option<bool>,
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
        random: super::random::Connection,
        enum_refs: super::enums::References,
    ) -> Result<(Command, Parameters)> {
        let mut parser = Parser {
            enum_refs,
            random,
            tokens: self.tokens.clone().into_iter(),
            prepared_division: self.integer_division,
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
            };
            if let (Command::BindError(message), _) =
                template.instantiate(self.random.clone(), Default::default())?
            {
                self.bind_error = Some(message);
            }
            return Ok(Some(Action::Prepare(name, template)));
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
            std::mem::take(&mut self.enum_refs),
        )))
    }
}

impl Session {
    pub(super) fn run_prepared(&mut self, action: Action) -> Result<Output> {
        match action {
            Action::Prepare(name, mut template) => {
                // Rebuilding the AST must not reinterpret operators under EXECUTE's settings.
                template.integer_division = Some(matches!(
                    self.division_mode(),
                    super::variables::DivisionMode::Integer
                ));
                if template.tokens.contains(&Token::Div) {
                    template.instantiate(self.random.clone(), Default::default())?;
                }
                self.prepared.insert(name, template);
            }
            Action::Deallocate(name) => {
                self.prepared.remove(&name);
            }
            Action::Execute(name, args, threads, lookups, refs) => {
                let template = self
                    .prepared
                    .get(&name)
                    .ok_or("unknown prepared statement")?;
                // Share named type slots with the arguments. The statement checks
                // their identities again under the catalog used for execution.
                let (command, params) = template.instantiate(self.random.clone(), refs.clone())?;
                let (command, params) = self.bind_deferred(command, Some(params))?;
                let mut params = params.unwrap();
                if !params.named() && args.len() != params.slots.len() {
                    return Err("parameter count mismatch".into());
                }
                if let Some(value) = threads {
                    value.get_or_init(|| self.committed.lock().unwrap().threads.count());
                }
                self.resolve_arguments(refs, lookups)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execute_rechecks_argument_types_before_writing() {
        let mut db = Session::default();
        db.execute(
            "create type e as enum ('z','a'); create table t(b boolean);
                    prepare p as insert into t select 'z'::e < 'a'::e",
        )
        .unwrap();
        let mut refs = crate::enums::References::new();
        refs.insert("e".into(), Default::default());
        let (command, _) = db.prepared["p"]
            .instantiate(db.random.clone(), refs.clone())
            .unwrap();
        db.resolve_arguments(refs, Default::default()).unwrap();
        db.connect()
            .execute("drop type e; create type e as enum ('a','z')")
            .unwrap();
        assert!(db.run(command).unwrap_err().contains("type e changed"));
        assert!(db.execute_one("select * from t").unwrap().rows.is_empty());
    }
}

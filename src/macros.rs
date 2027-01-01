use super::{Catalog, Command, Expr, Parser, Result, Token, Value};
use std::{collections::HashMap, rc::Rc, sync::Arc};

pub(super) type Definitions = Arc<HashMap<String, Arc<Definition>>>;

pub(super) struct Definition {
    params: Vec<String>,
    body: Vec<Token>,
    pub(super) division: super::prepared::Slot,
}

// Definitions staged by an earlier CREATE in this batch have no mode yet.
// Reparse calls after CREATE runs so constant folding sees the actual operator.
pub(super) fn needs_division_binding(tokens: &[Token], macros: &Definitions) -> bool {
    if tokens.contains(&Token::Div) {
        return true;
    }
    !macros.is_empty()
        && tokens.windows(2).any(|pair| match pair {
            [Token::Word(w), Token::LParen] => macros.contains_key(&w.value.to_ascii_lowercase()),
            _ => false,
        })
        && macros
            .values()
            .any(|def| def.division.get().is_none() && def.body.contains(&Token::Div))
}

impl Catalog {
    pub(super) fn insert_macro(&mut self, name: String, definition: Arc<Definition>) -> Result<()> {
        if self.macros.contains_key(&name) {
            return Err(format!("macro {name} already exists"));
        }
        Arc::make_mut(&mut self.macros).insert(name, definition);
        Ok(())
    }
}

struct Scope {
    args: HashMap<String, Argument>,
    division: super::prepared::Slot,
}

struct Replay {
    tokens: Vec<Token>,
    scope: Option<Rc<Scope>>,
    position: usize,
}

struct Argument {
    replay: Option<Replay>,
    expr: Expr,
    size: usize,
    depth: u8,
}

#[derive(Default)]
pub(super) struct Expansion {
    scope: Option<Rc<Scope>>,
    size: usize,
    deepest: u8,
    nesting: u8,
}

impl Expansion {
    pub(super) fn division(&self) -> Option<&super::prepared::Slot> {
        self.scope.as_ref().map(|scope| &scope.division)
    }

    // Count copied subtrees, not just the number of calls. Repeated arguments
    // can otherwise produce exponential growth in a short expression.
    fn visit(&mut self, depth: u8, token: &Token) -> Result<()> {
        self.deepest = self.deepest.max(depth);
        self.size += 1 + match token {
            Token::SingleQuotedString(s) => s.len() / 256,
            Token::Word(w) => w.value.len() / 256,
            _ => 0,
        };
        if self.size > 4096 {
            return Err("macro expansion limit".into());
        }
        Ok(())
    }
}

impl Parser {
    pub(super) fn macro_argument(&mut self, name: &str, depth: u8) -> Result<Option<Expr>> {
        let Some(scope) = self.expansion.scope.clone() else {
            return Ok(None);
        };
        let arg = scope
            .args
            .get(name)
            .ok_or_else(|| format!("unknown macro parameter {name}"))?;
        // Cloned expressions share subquery cells, window slots and random streams. Reparse
        // in the caller's scope so each occurrence registers its own input.
        if let Some(replay) = &arg.replay {
            let tokens = std::mem::replace(&mut self.tokens, replay.tokens.clone().into_iter());
            let scope = std::mem::replace(&mut self.expansion.scope, replay.scope.clone());
            let position = self
                .parameters
                .as_mut()
                .map(|p| std::mem::replace(&mut p.highest_position, replay.position));
            let expr = self.expr(0, depth + 1)?;
            self.tokens = tokens;
            self.expansion.scope = scope;
            if let Some(position) = position {
                self.parameters.as_mut().unwrap().highest_position = position;
            }
            return Ok(Some(expr));
        }
        self.expansion.size += arg.size;
        if self.expansion.size > 4096 || depth + arg.depth > 64 {
            return Err("macro expansion limit".into());
        }
        self.expansion.deepest = self.expansion.deepest.max(depth + arg.depth);
        Ok(Some(arg.expr.clone()))
    }

    pub(super) fn create_macro(&mut self) -> Result<Command> {
        self.require("create")?;
        self.require("macro")?;
        let name = self.ident()?;
        self.expect(Token::LParen)?;
        let mut params = Vec::new();
        let mut scope = HashMap::new();
        if !self.eat(Token::RParen) {
            loop {
                let param = self.ident()?;
                let placeholder = Argument {
                    replay: None,
                    expr: Expr::Literal(Value::Null),
                    size: 1,
                    depth: 0,
                };
                if scope.insert(param.clone(), placeholder).is_some() {
                    return Err("duplicate macro parameter".into());
                }
                params.push(param);
                if !self.eat(Token::Comma) {
                    self.expect(Token::RParen)?;
                    break;
                }
            }
        }
        self.require("as")?;
        let len = self
            .tokens
            .as_slice()
            .iter()
            .take_while(|t| **t != Token::SemiColon)
            .count();
        let body: Vec<_> = self.tokens.by_ref().take(len).collect();
        // Check syntax and parameter scope now, but defer type binding until
        // each call. Do not retain statement-specific slots in the catalog.
        let mut check = Parser {
            macros: self.macros.clone(),
            tokens: body.clone().into_iter(),
            ..Default::default()
        };
        check.expansion.scope = Some(Rc::new(Scope {
            args: scope,
            division: Default::default(),
        }));
        check.expr(0, 0)?;
        if check.peek() != &Token::EOF
            || !check.inputs.is_empty()
            || check.lookups.variable_count() != 0
        {
            return Err("expected scalar macro body".into());
        }
        let definition = Arc::new(Definition {
            params,
            body,
            division: Default::default(),
        });
        // A batch parses before it runs; stage definitions only in this parser.
        Arc::make_mut(&mut self.macros).insert(name.clone(), definition.clone());
        Ok(Command::CreateMacro(name, definition))
    }

    pub(super) fn macro_definition(&self) -> Option<&Arc<Definition>> {
        if self.macros.is_empty() {
            return None;
        }
        let [Token::Word(word), Token::LParen, ..] = self.tokens.as_slice() else {
            return None;
        };
        let name = word.value.to_ascii_lowercase();
        if word.quote_style.is_none() && matches!(name.as_str(), "not" | "case" | "cast") {
            return None;
        }
        // COUNT(*) and COUNT() denote row counts in every expression context.
        if name == "count"
            && matches!(
                self.tokens.as_slice().get(2),
                Some(Token::Mul | Token::RParen)
            )
        {
            return None;
        }
        self.macros.get(&name)
    }

    pub(super) fn macro_call(&mut self, depth: u8) -> Result<Option<Expr>> {
        if self.expansion.nesting != 0 {
            self.expansion
                .visit(depth, self.tokens.as_slice().first().unwrap_or(&Token::EOF))?;
        }
        let Some(definition) = self.macro_definition().cloned() else {
            return Ok(None);
        };
        self.tokens.nth(1);
        if self.expansion.nesting >= 16 {
            return Err("macro nesting limit".into());
        }
        if self.expansion.nesting == 0 {
            self.expansion.size = 0;
            self.expansion.deepest = 0;
        }
        self.expansion.nesting += 1;
        let mut args = HashMap::new();
        let remaining = self.tokens.len();
        let mut level = 0;
        let len = self
            .tokens
            .as_slice()
            .iter()
            .take_while(|token| {
                match token {
                    Token::LParen => level += 1,
                    Token::RParen if level == 0 => return false,
                    Token::RParen => level -= 1,
                    _ => {}
                }
                true
            })
            .count();
        let source = self.tokens.as_slice()[..len].to_vec();
        for (index, param) in definition.params.iter().enumerate() {
            if index != 0 {
                self.expect(Token::Comma)?;
            }
            let start = self.expansion.size;
            let previous = std::mem::take(&mut self.expansion.deepest);
            let input_start = self.inputs.len();
            let lookup_start = self.lookups.variable_count();
            let window_start = self.qualify_windows.as_ref().map_or(0, Vec::len);
            let offset = remaining - self.tokens.len();
            let position = self.parameters.as_ref().map_or(0, |p| p.highest_position);
            let expr = self.expr(0, depth + 1)?;
            let has_windows = self
                .qualify_windows
                .as_ref()
                .is_some_and(|windows| windows.len() != window_start);
            let replay = (self.inputs.len() != input_start || has_windows || expr.is_volatile())
                .then(|| {
                    if let Some(windows) = &mut self.qualify_windows {
                        windows.truncate(window_start);
                    }
                    self.inputs.truncate(input_start);
                    self.lookups.truncate_variables(lookup_start);
                    Replay {
                        tokens: source[offset..remaining - self.tokens.len()].to_vec(),
                        scope: self.expansion.scope.clone(),
                        position,
                    }
                });
            let height = self.expansion.deepest.saturating_sub(depth + 1);
            self.expansion.deepest = previous.max(self.expansion.deepest);
            args.insert(
                param.clone(),
                Argument {
                    replay,
                    expr,
                    size: self.expansion.size - start,
                    depth: height,
                },
            );
        }
        self.expect(Token::RParen)?;

        let caller = std::mem::replace(&mut self.tokens, definition.body.clone().into_iter());
        let scope = self.expansion.scope.replace(Rc::new(Scope {
            args,
            division: definition.division.clone(),
        }));
        let expr = self.expr(0, depth + 1)?;
        if self.peek() != &Token::EOF {
            return Err("unexpected tokens in macro body".into());
        }
        self.tokens = caller;
        self.expansion.scope = scope;
        self.expansion.nesting -= 1;
        Ok(Some(expr))
    }
}

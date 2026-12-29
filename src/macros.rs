use super::{Catalog, Command, Expr, Parser, Result, Token, Value};
use std::{collections::HashMap, sync::Arc};

pub(super) type Definitions = Arc<HashMap<String, Arc<Definition>>>;

pub(super) struct Definition {
    params: Vec<String>,
    body: Vec<Token>,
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

struct Argument {
    expr: Expr,
    size: usize,
    depth: u8,
}

#[derive(Default)]
pub(super) struct Expansion {
    scope: Option<HashMap<String, Argument>>,
    size: usize,
    deepest: u8,
    nesting: u8,
}

impl Expansion {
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

    pub(super) fn argument(&mut self, name: &str, depth: u8) -> Result<Option<Expr>> {
        let Some(scope) = &self.scope else {
            return Ok(None);
        };
        let arg = scope
            .get(name)
            .ok_or_else(|| format!("unknown macro parameter {name}"))?;
        self.size += arg.size;
        if self.size > 4096 || depth + arg.depth > 64 {
            return Err("macro expansion limit".into());
        }
        self.deepest = self.deepest.max(depth + arg.depth);
        Ok(Some(arg.expr.clone()))
    }
}

impl Parser {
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
        check.expansion.scope = Some(scope);
        check.expr(0, 0)?;
        if check.peek() != &Token::EOF || !check.inputs.is_empty() || !check.lookups.is_empty() {
            return Err("expected scalar macro body".into());
        }
        let definition = Arc::new(Definition { params, body });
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
        for (index, param) in definition.params.iter().enumerate() {
            if index != 0 {
                self.expect(Token::Comma)?;
            }
            let start = self.expansion.size;
            let previous = std::mem::take(&mut self.expansion.deepest);
            let expr = self.expr(0, depth + 1)?;
            let height = self.expansion.deepest.saturating_sub(depth + 1);
            self.expansion.deepest = previous.max(self.expansion.deepest);
            args.insert(
                param.clone(),
                Argument {
                    expr,
                    size: self.expansion.size - start,
                    depth: height,
                },
            );
        }
        self.expect(Token::RParen)?;

        let caller = std::mem::replace(&mut self.tokens, definition.body.clone().into_iter());
        let scope = self.expansion.scope.replace(args);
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

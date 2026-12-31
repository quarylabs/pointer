use super::{Expr, Parser, Result, Token, Value};

#[derive(Clone, Copy)]
pub(super) struct Like {
    insensitive: bool,
    negated: bool,
}

impl Parser {
    pub(super) fn like_operator(&mut self) -> Result<Option<Like>> {
        let not = self.at_keyword(0, "not");
        let i = usize::from(not);
        let (insensitive, negated) = match self.tokens.as_slice().get(i) {
            Some(Token::DoubleTilde) => (false, false),
            Some(Token::DoubleTildeAsterisk) => (true, false),
            Some(Token::ExclamationMarkDoubleTilde) => (false, true),
            Some(Token::ExclamationMarkDoubleTildeAsterisk) => (true, true),
            _ if self.at_keyword(i, "like") => (false, false),
            _ if self.at_keyword(i, "ilike") => (true, false),
            _ => return Ok(None),
        };
        if not && negated {
            return Err("LIKE operator is already negated".into());
        }
        self.tokens.nth(i);
        Ok(Some(Like {
            insensitive,
            negated: not || negated,
        }))
    }

    pub(super) fn like_function(&mut self, depth: u8) -> Result<Option<Expr>> {
        let (insensitive, negated) = if self.function("like_escape") {
            (false, false)
        } else if self.function("ilike_escape") {
            (true, false)
        } else if self.function("not_like_escape") {
            (false, true)
        } else if self.function("not_ilike_escape") {
            (true, true)
        } else {
            return Ok(None);
        };
        let input = self.expr(0, depth + 1)?;
        self.expect(Token::Comma)?;
        let pattern = self.expr(0, depth + 1)?;
        self.expect(Token::Comma)?;
        let escape = self.expr(0, depth + 1)?;
        self.expect(Token::RParen)?;
        Ok(Some(Expr::Like(
            Like {
                insensitive,
                negated,
            },
            vec![input, pattern, escape],
        )))
    }
}

impl Like {
    pub(super) fn sql_operator(self) -> &'static str {
        match (self.negated, self.insensitive) {
            (false, false) => "LIKE",
            (false, true) => "ILIKE",
            (true, false) => "NOT LIKE",
            (true, true) => "NOT ILIKE",
        }
    }

    pub(super) fn eval(self, args: &[Expr], row: &[Value]) -> super::ScalarResult<Value> {
        let input = args[0].eval(row)?;
        let pattern = args[1].eval(row)?;
        let escape = args.get(2).map(|arg| arg.eval(row)).transpose()?;
        if matches!(input, Value::Null)
            || matches!(pattern, Value::Null)
            || matches!(escape, Some(Value::Null))
        {
            return Ok(Value::Null);
        }
        let (Value::Text(input), Value::Text(pattern)) = (input, pattern) else {
            return Err("LIKE expects VARCHAR operands".into());
        };
        let escape = match escape {
            None => None,
            Some(Value::Text(s)) if s.len() <= 1 => s.chars().next(),
            Some(Value::Text(_)) => {
                return Err(
                    "Invalid escape string. Escape string must be empty or one character.".into(),
                );
            }
            _ => return Err("ESCAPE expects VARCHAR".into()),
        };
        Ok(Value::Bool(
            self.matches(&input, &pattern, escape)? != self.negated,
        ))
    }

    fn fold(self, c: char) -> char {
        if self.insensitive {
            // DuckDB uses simple lowercase (one scalar even for U+0130).
            c.to_lowercase().next().unwrap()
        } else {
            c
        }
    }

    fn matches(self, input: &str, pattern: &str, escape: Option<char>) -> Result<bool> {
        let escape = escape.map(|c| self.fold(c));
        let mut text = input.chars();
        let mut pat = pattern.chars();
        let mut retry = None;
        loop {
            let token = pat.next().map(|c| self.fold(c));
            let matched = match token {
                None if text.as_str().is_empty() => return Ok(true),
                None => false,
                Some(c) if Some(c) == escape => {
                    let literal = pat
                        .next()
                        .ok_or("Like pattern must not end with escape character!")?;
                    text.next()
                        .is_some_and(|t| self.fold(t) == self.fold(literal))
                }
                Some('%') => {
                    if pat.as_str().is_empty() {
                        return Ok(true);
                    }
                    // Only the last % needs to expand. Save its suffix without recursion.
                    retry = Some((text.clone(), pat.clone()));
                    continue;
                }
                Some('_') => text.next().is_some(),
                Some(c) => text.next().is_some_and(|t| self.fold(t) == c),
            };
            if !matched {
                let Some((start, suffix)) = &mut retry else {
                    return Ok(false);
                };
                if start.next().is_none() {
                    return Ok(false);
                }
                text = start.clone();
                pat = suffix.clone();
            }
        }
    }
}

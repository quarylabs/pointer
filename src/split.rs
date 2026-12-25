use super::{Expr, List, Parser, Result, Token, Type, Value, list::Budget};
use regex::{Regex, RegexBuilder};

pub(super) struct Call {
    pub(super) args: [Expr; 2],
    options: Option<Options>,
    compiled: Option<Regex>,
}

#[derive(Default)]
struct Options {
    insensitive: bool,
    literal: bool,
    dot_nl: bool,
}

impl Options {
    fn compile(&self, pattern: &str) -> Result<Regex> {
        let escaped;
        let pattern = if self.literal {
            escaped = regex::escape(pattern);
            &escaped
        } else {
            pattern
        };
        RegexBuilder::new(pattern)
            .case_insensitive(self.insensitive)
            .dot_matches_new_line(self.dot_nl)
            .build()
            .map_err(|e| e.to_string().into())
    }
}

pub(super) enum Kind {
    Literal,
    Regex,
    Table,
}

impl Parser {
    pub(super) fn split_expr(&mut self, depth: u8) -> Result<Option<Expr>> {
        let kind = if self.function("string_split")
            || self.function("str_split")
            || self.function("string_to_array")
            || self.function("split")
        {
            Kind::Literal
        } else if self.function("string_split_regex")
            || self.function("str_split_regex")
            || self.function("regexp_split_to_array")
        {
            Kind::Regex
        } else {
            return Ok(None);
        };
        self.split_args(depth, kind).map(Some)
    }

    pub(super) fn split_args(&mut self, depth: u8, kind: Kind) -> Result<Expr> {
        let input = self.expr(0, depth + 1)?;
        self.expect(Token::Comma)?;
        let delimiter = self.expr(0, depth + 1)?;
        let mut options = (!matches!(kind, Kind::Literal)).then(Options::default);
        if matches!(kind, Kind::Regex)
            && let Some(opts) = &mut options
            && self.eat(Token::Comma)
        {
            let Expr::Literal(Value::Text(flags)) = self.expr(0, depth + 1)? else {
                return Err("regex options must be a constant string".into());
            };
            for flag in flags.chars() {
                match flag {
                    'i' | 'c' => opts.insensitive = flag == 'i',
                    'l' => opts.literal = true,
                    'm' | 'n' | 'p' | 's' => opts.dot_nl = flag == 's',
                    ' ' | '\t' | '\n' => (),
                    _ => return Err(format!("unrecognized regex option {flag}").into()),
                }
            }
        }
        self.expect(Token::RParen)?;
        // Cache valid literals, but report invalid patterns only when evaluated.
        let compiled = match (&options, &delimiter) {
            (Some(opts), Expr::Literal(Value::Text(pattern))) => opts.compile(pattern).ok(),
            _ => None,
        };
        Ok(Expr::Split(Box::new(Call {
            args: [input, delimiter],
            options,
            compiled,
        })))
    }
}

impl Call {
    pub(super) fn eval(&self, row: &[Value]) -> Result<Value> {
        let input = match self.args[0].eval(row)? {
            Value::Null => return Ok(Value::Null),
            Value::Text(s) => s,
            _ => return Err("expected string input".into()),
        };
        let ty = Type::Text.list();
        let delimiter = match self.args[1].eval(row)? {
            Value::Null => return List::build(ty, vec![Value::Text(input)]),
            Value::Text(s) => s,
            _ => return Err("expected string delimiter".into()),
        };
        let mut parts = Vec::new();
        let mut budget = Budget::default();
        let mut emit = |part: &str| -> Result<()> {
            let value = Value::Text(part.to_owned());
            budget.charge(&value)?;
            parts.push(value);
            Ok(())
        };
        if delimiter.is_empty() {
            for (i, c) in input.char_indices() {
                emit(&input[i..i + c.len_utf8()])?;
            }
        } else if let Some(opts) = &self.options {
            let dynamic;
            let re = if let Some(re) = &self.compiled {
                re
            } else {
                dynamic = opts.compile(&delimiter)?;
                &dynamic
            };
            let mut start = 0;
            // Keep anchors relative to the full input. An empty match at
            // the cursor consumes one character as a field, not a separator.
            while start < input.len()
                && let Some(m) = re.find_at(&input, start)
            {
                if m.end() == start {
                    let next = start + input[start..].chars().next().unwrap().len_utf8();
                    if next == input.len() {
                        break;
                    }
                    emit(&input[start..next])?;
                    start = next;
                } else {
                    emit(&input[start..m.start()])?;
                    start = m.end();
                }
            }
            emit(&input[start..])?;
        } else {
            for part in input.split(&delimiter) {
                emit(part)?;
            }
        }
        List::build(ty, parts)
    }
}

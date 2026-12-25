mod document;
mod path;

use super::{Expr, List, Parser, Result, Token, Type, Value};
use document::Node;

pub(super) fn parse_path(parser: &mut Parser, min: u8, depth: u8) -> Result<Expr> {
    let tokens = parser.tokens.as_slice();
    let parens = tokens.iter().take_while(|t| **t == Token::LParen).count();
    if tokens.get(parens) != Some(&Token::LBracket) {
        return parser.expr(min, depth);
    }
    if usize::from(depth) + parens > 64 {
        return Err("expression depth limit".into());
    }
    parser.tokens.nth(parens);
    let mut paths = Vec::new();
    while !parser.eat(Token::RBracket) {
        let Some(Token::SingleQuotedString(key)) = parser.tokens.next() else {
            return Err("expected constant non-null JSON path string".into());
        };
        let path = Value::Text(key);
        Node::Null.lookup(&path)?;
        paths.push(path);
        if !parser.eat(Token::Comma) {
            parser.expect(Token::RBracket)?;
            break;
        }
    }
    for _ in 0..parens {
        parser.expect(Token::RParen)?;
    }
    // Casts and arithmetic bind more tightly than arrows. They would modify
    // the path list, not the result, and only bare constant lists are supported.
    if matches!(
        parser.peek(),
        Token::DoubleColon
            | Token::Plus
            | Token::Minus
            | Token::Mul
            | Token::Div
            | Token::DuckIntDiv
            | Token::Mod
    ) {
        return Err("expected constant JSON path list".into());
    }
    Ok(Expr::Literal(Value::List(
        List {
            ty: Type::List(&Type::Text),
            values: paths,
        }
        .into(),
    )))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Function {
    Valid,
    Extract,
    String,
    Exists,
    Type,
    Length,
    Value,
    Compact,
}

impl Function {
    pub fn parse(parser: &mut Parser) -> Option<Self> {
        let [Token::Word(word), Token::LParen, ..] = parser.tokens.as_slice() else {
            return None;
        };
        if word.quote_style.is_some() {
            return None;
        }
        let fun = match word.value.to_ascii_lowercase().as_str() {
            "json_valid" => Self::Valid,
            "json_extract" | "json_extract_path" => Self::Extract,
            "json_extract_string" | "json_extract_path_text" => Self::String,
            "json_exists" => Self::Exists,
            "json_type" => Self::Type,
            "json_array_length" => Self::Length,
            "json_value" => Self::Value,
            "json" => Self::Compact,
            _ => return None,
        };
        parser.tokens.next();
        parser.tokens.next();
        Some(fun)
    }

    pub fn arguments(self, parser: &mut Parser, depth: u8) -> Result<Expr> {
        let input = parser.expr(0, depth)?;
        let path = match self {
            Self::Valid | Self::Compact => None,
            Self::Type | Self::Length if parser.peek() == &Token::RParen => None,
            _ => {
                parser.expect(Token::Comma)?;
                Some(Box::new(parse_path(parser, 0, depth)?))
            }
        };
        parser.expect(Token::RParen)?;
        self.expression(input, path)
    }

    pub fn expression(self, input: Expr, path: Option<Box<Expr>>) -> Result<Expr> {
        if let Some(Expr::Literal(p @ Value::Text(_))) = path.as_deref() {
            Node::Null.lookup(p)?;
        }
        Ok(Expr::Json(self, Box::new(input), path))
    }

    fn scalar_type(self) -> &'static Type {
        match self {
            Self::Valid | Self::Exists => &Type::Bool,
            Self::Extract | Self::Compact => &Type::Json,
            Self::String | Self::Type | Self::Value => &Type::Text,
            Self::Length => &Type::Int,
        }
    }

    pub fn ty(self, path: Option<&Expr>) -> Type {
        if matches!(path, Some(Expr::Literal(Value::List(_)))) {
            Type::List(self.scalar_type())
        } else {
            *self.scalar_type()
        }
    }

    pub fn eval(self, input: Value, path: Option<&Expr>, row: &[Value]) -> Result<Value> {
        let ty = self.ty(path);
        let path = path.map(|p| p.eval(row)).transpose()?;
        if matches!(path, Some(Value::List(_))) && !matches!(ty, Type::List(_)) {
            return Err("JSON path list must be constant".into());
        }
        if input == Value::Null || path == Some(Value::Null) {
            return Ok(Value::Null);
        }
        let (Value::Text(s) | Value::Json(s)) = input else {
            return Err("expected JSON or VARCHAR".into());
        };
        let parsed = Node::parse(&s);
        if self == Self::Valid {
            return match parsed {
                Ok(_) => Ok(Value::Bool(true)),
                Err(document::MALFORMED) => Ok(Value::Bool(false)),
                Err(e) => Err(e.into()),
            };
        }
        let root = parsed?;
        let node = match path {
            Some(Value::List(paths)) => {
                let values = self.project_many(&root, paths.as_slice())?;
                return Ok(Value::List(List { ty, values }.into()));
            }
            Some(p) => root.lookup(&p)?,
            None => Some(&root),
        };
        self.project(node)
    }

    fn project_many(self, root: &Node, paths: &[Value]) -> Result<Vec<Value>> {
        // Repeated paths can expand a small input into a very large list.
        let mut bytes = 0;
        paths
            .iter()
            .map(|p| {
                let value = self.project(root.lookup(p)?)?;
                bytes += size_of::<Value>()
                    + match &value {
                        Value::Text(s) | Value::Json(s) => s.len(),
                        _ => 0,
                    };
                if bytes > 32 * 1024 * 1024 {
                    return Err("JSON list materialization limit".into());
                }
                Ok(value)
            })
            .collect()
    }

    fn project(self, node: Option<&Node>) -> Result<Value> {
        if self == Self::Exists {
            return Ok(Value::Bool(node.is_some()));
        }
        let Some(node) = node else {
            return Ok(Value::Null);
        };
        Ok(match self {
            Self::Extract | Self::Compact => Value::Json(node.to_string()),
            Self::Type => Value::Text(node.kind().into()),
            Self::Length => Value::Int(match node {
                Node::Array(items) => items.len().try_into().map_err(|_| "JSON array too long")?,
                _ => 0,
            }),
            Self::String => match node {
                Node::Null => Value::Null,
                Node::String(s) => Value::Text(s.clone()),
                _ => Value::Text(node.to_string()),
            },
            Self::Value => match node {
                Node::Array(_) | Node::Object(_) | Node::Null => Value::Null,
                _ => Value::Text(node.to_string()),
            },
            Self::Valid | Self::Exists => unreachable!(),
        })
    }
}

pub(super) fn cast(input: Value, target: Type) -> Result<Value> {
    if target == Type::Json {
        if let Value::List(list) = input {
            let items = list
                .as_slice()
                .iter()
                .map(|item| {
                    Ok(match item {
                        Value::Null => Node::Null,
                        Value::Text(s) => Node::String(s.clone()),
                        Value::Json(s) => Node::parse(s)?,
                        Value::Bool(b) => Node::Bool(*b),
                        Value::Int(n) => Node::Number(n.to_string()),
                        _ => return Err("unsupported JSON list element".into()),
                    })
                })
                .collect::<Result<_>>()?;
            let text = Node::Array(items).to_string();
            Node::parse(&text)?;
            return Ok(Value::Json(text));
        }
        let text = input.to_string();
        Node::parse(&text)?;
        return Ok(Value::Json(text));
    }
    let Value::Json(text) = input else {
        unreachable!()
    };
    match Node::parse(&text)? {
        Node::Null => Ok(Value::Null),
        Node::Bool(b) if target == Type::Bool => Ok(Value::Bool(b)),
        Node::Bool(b) => Value::Int(i32::from(b)).cast(target),
        Node::Number(s) if target == Type::Bool => Ok(Value::Bool(
            s.parse::<f64>().map_err(|_| "invalid JSON number")? != 0.,
        )),
        Node::Number(s) if s.contains(['.', 'e', 'E']) => {
            Value::Real(s.parse().map_err(|_| "invalid JSON number")?).cast(target)
        }
        Node::String(s) if target == Type::Bool => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "1" => Ok(Value::Bool(true)),
            "false" | "f" | "no" | "n" | "0" => Ok(Value::Bool(false)),
            _ => Err("invalid JSON boolean".into()),
        },
        Node::Number(s) | Node::String(s) => Value::Text(s).cast(target),
        _ => Err("cannot cast JSON container to scalar".into()),
    }
}

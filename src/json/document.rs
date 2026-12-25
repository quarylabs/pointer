type Result<T> = std::result::Result<T, &'static str>;
use std::fmt::{self, Display};

pub(super) const MALFORMED: &str = "Malformed JSON";
const DEPTH_LIMIT: &str = "JSON nesting limit";

// Unlike a map, DuckDB retains member order and repeated keys, and reads the first match.
pub(super) enum Node {
    Null,
    Bool(bool),
    String(String),
    Number(String),
    Array(Vec<Node>),
    Object(Vec<(String, Node)>),
}

impl Node {
    pub fn parse(mut input: &str) -> Result<Self> {
        let node = read(&mut input, 0)?;
        whitespace(&mut input);
        if !input.is_empty() {
            return Err(MALFORMED);
        }
        Ok(node)
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Null => "NULL",
            Self::Bool(_) => "BOOLEAN",
            Self::String(_) => "VARCHAR",
            Self::Number(n) if n.parse::<u64>().is_ok() => "UBIGINT",
            Self::Number(n) if n.parse::<i64>().is_ok() => "BIGINT",
            Self::Number(_) => "DOUBLE",
            Self::Array(_) => "ARRAY",
            Self::Object(_) => "OBJECT",
        }
    }
}

impl Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Null => f.write_str("null"),
            Self::Bool(b) => b.fmt(f),
            Self::String(s) => f.write_str(&serde_json::to_string(s).unwrap()),
            Self::Number(n) => f.write_str(n),
            Self::Array(items) => {
                f.write_str("[")?;
                for (i, item) in items.iter().enumerate() {
                    if i != 0 {
                        f.write_str(",")?;
                    }
                    item.fmt(f)?;
                }
                f.write_str("]")
            }
            Self::Object(fields) => {
                f.write_str("{")?;
                for (i, (key, v)) in fields.iter().enumerate() {
                    if i != 0 {
                        f.write_str(",")?;
                    }
                    write!(f, "{}:{v}", serde_json::to_string(key).unwrap())?;
                }
                f.write_str("}")
            }
        }
    }
}

fn whitespace(s: &mut &str) {
    *s = s.trim_start_matches([' ', '\r', '\n', '\t']);
}

pub(super) fn quoted(s: &mut &str) -> Result<String> {
    let mut strings = serde_json::Deserializer::from_str(s).into_iter::<String>();
    let value = strings.next().and_then(|x| x.ok()).ok_or(MALFORMED)?;
    *s = &s[strings.byte_offset()..];
    Ok(value)
}

fn read(s: &mut &str, depth: usize) -> Result<Node> {
    if depth > 128 {
        return Err(DEPTH_LIMIT);
    }
    whitespace(s);
    match s.as_bytes().first() {
        Some(b'"') => quoted(s).map(Node::String),
        Some(b'[' | b'{') => {
            let object = s.starts_with('{');
            let end = if object { '}' } else { ']' };
            *s = &s[1..];
            whitespace(s);
            let mut fields = vec![];
            let mut items = vec![];
            // DuckDB allows a single trailing comma.
            while !s.starts_with(end) {
                if object {
                    if !s.starts_with('"') {
                        return Err(MALFORMED);
                    }
                    let key = quoted(s)?;
                    whitespace(s);
                    *s = s.strip_prefix(':').ok_or(MALFORMED)?;
                    fields.push((key, read(s, depth + 1)?));
                } else {
                    items.push(read(s, depth + 1)?);
                }
                whitespace(s);
                let Some(rest) = s.strip_prefix(',') else {
                    break;
                };
                *s = rest;
                whitespace(s);
            }
            *s = s.strip_prefix(end).ok_or(MALFORMED)?;
            Ok(if object {
                Node::Object(fields)
            } else {
                Node::Array(items)
            })
        }
        _ => {
            let len = s
                .find([',', ']', '}', ' ', '\r', '\n', '\t'])
                .unwrap_or(s.len());
            let token = &s[..len];
            *s = &s[len..];
            Ok(match token {
                "true" => Node::Bool(true),
                "false" => Node::Bool(false),
                "null" => Node::Null,
                _ => Node::Number(number(token)?),
            })
        }
    }
}

fn number(token: &str) -> Result<String> {
    match token.to_ascii_lowercase().as_str() {
        "nan" | "-nan" => return Ok("NaN".into()),
        "inf" | "infinity" => return Ok("Infinity".into()),
        "-inf" | "-infinity" => return Ok("-Infinity".into()),
        _ => {}
    }
    let n = serde_json::from_str::<serde_json::Number>(token).map_err(|_| MALFORMED)?;
    if token.contains(['.', 'e', 'E'])
        && let Some(float) = n.as_f64()
    {
        return Ok(serde_json::to_string(&float).unwrap());
    }
    Ok(n.to_string())
}

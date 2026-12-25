use super::{Result, Type, Value};
use std::{cmp::Ordering, fmt, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Shape {
    List,
    Array(usize),
}

impl Type {
    pub(crate) fn sequence(self, shape: Shape) -> Self {
        let mut depth = 1;
        let mut current = &self;
        while let Self::Sequence(child, _) = current {
            depth += 1;
            current = child;
        }
        if depth > 64 || self == Self::Mixed || matches!(shape, Shape::Array(0 | 100_001..)) {
            return Self::Mixed;
        }
        Self::Sequence(Arc::new(self), shape)
    }
}

pub(crate) const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Sequence {
    ty: Type,
    values: Vec<Value>,
    // Charge shared children at their expanded size, including nested text.
    bytes: usize,
}

impl Sequence {
    pub(crate) fn materialized_bytes(&self) -> usize {
        self.bytes
    }

    pub fn as_slice(&self) -> &[Value] {
        &self.values
    }

    pub fn is_array(&self) -> bool {
        matches!(self.ty, Type::Sequence(_, Shape::Array(_)))
    }

    pub(crate) fn ty(&self) -> Type {
        self.ty.clone()
    }

    pub(crate) fn build(ty: Type, values: Vec<Value>, fallible: bool) -> Result<Value> {
        let Type::Sequence(child, shape) = &ty else {
            return Err("incompatible elements or invalid array size".into());
        };
        if let Shape::Array(n) = shape
            && *n != values.len()
        {
            if fallible {
                return Ok(Value::Null);
            }
            return Err(format!("expected array of size {n}, got {}", values.len()));
        }
        let values = values
            .into_iter()
            .map(|v| {
                if fallible {
                    v.try_cast(child.as_ref().clone())
                } else {
                    v.cast(child.as_ref().clone())
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let mut bytes = size_of::<Self>();
        for v in &values {
            bytes += size_of::<Value>()
                + match v {
                    Value::Sequence(child) => child.bytes,
                    Value::Text(s) => s.len(),
                    _ => 0,
                };
            if bytes > MAX_BYTES {
                return Err("sequence materialization limit".into());
            }
        }
        Ok(Value::Sequence(Arc::new(Self { ty, values, bytes })))
    }

    pub(crate) fn cast(input: Value, ty: Type, fallible: bool) -> Result<Value> {
        let values = match input {
            Value::Sequence(v) => Arc::unwrap_or_clone(v).values,
            Value::Text(s) => match parse_children(&s) {
                Ok(values) => values,
                Err(_) if fallible => return Ok(Value::Null),
                Err(e) => return Err(e),
            },
            _ if fallible => return Ok(Value::Null),
            _ => return Err("expected list or array".into()),
        };
        Self::build(ty, values, fallible)
    }

    pub(crate) fn compare(&self, other: &Self) -> Result<Ordering> {
        for (a, b) in self.values.iter().zip(&other.values) {
            let order = match (a, b) {
                (Value::Null, Value::Null) => Ordering::Equal,
                (Value::Null, _) => Ordering::Greater,
                (_, Value::Null) => Ordering::Less,
                _ => a.compare(b)?,
            };
            if !order.is_eq() {
                return Ok(order);
            }
        }
        Ok(self.values.len().cmp(&other.values.len()))
    }
}

impl fmt::Display for Sequence {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "[")?;
        for (i, v) in self.values.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            display_child(f, v)?;
        }
        write!(f, "]")
    }
}
fn display_child(f: &mut fmt::Formatter, v: &Value) -> fmt::Result {
    if let Value::Text(s) = v
        && (s.is_empty()
            || s.eq_ignore_ascii_case("NULL")
            || s.trim() != s
            || s.contains([',', '[', ']', '\'', '"', '\\']))
    {
        write!(f, "'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))?;
    } else {
        write!(f, "{v}")?;
    }
    Ok(())
}

// Split only at top-level commas; nested casts consume their own brackets.
fn parse_children(text: &str) -> Result<Vec<Value>> {
    let body = text
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or("expected bracketed array")?;
    if body.trim().is_empty() {
        return Ok(vec![]);
    }
    let mut values = vec![];
    let mut depth = 0usize;
    let mut start = 0;
    let mut chars = body.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\'' | '"' => loop {
                match chars.next() {
                    Some((_, q)) if q == c => break,
                    Some((_, '\\')) => {
                        chars.next().ok_or("unfinished escape")?;
                    }
                    Some(_) => (),
                    None => return Err("unfinished quoted element".into()),
                }
            },
            '[' => depth += 1,
            ']' => depth = depth.checked_sub(1).ok_or("unexpected ]")?,
            ',' if depth == 0 => {
                values.push(parse_child(&body[start..i])?);
                start = i + 1;
            }
            _ => (),
        }
    }
    if depth != 0 {
        return Err("unfinished nested array".into());
    }
    values.push(parse_child(&body[start..])?);
    Ok(values)
}

fn parse_child(raw: &str) -> Result<Value> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("null") {
        return Ok(Value::Null);
    }
    if let Some(q @ ('\'' | '"')) = s.chars().next() {
        let mut chars = s[1..].chars();
        let mut out = String::new();
        while let Some(c) = chars.next() {
            if c == q {
                if !chars.as_str().is_empty() {
                    return Err("unexpected text after quoted element".into());
                }
                return Ok(Value::Text(out));
            }
            out.push(if c == '\\' {
                chars.next().ok_or("unfinished escape")?
            } else {
                c
            });
        }
        return Err("unfinished quoted element".into());
    }
    Ok(Value::Text(s.into()))
}

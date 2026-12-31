use super::{Node, Result, Value};

// DuckDB JSONPath only unescapes quotes and backslashes, not JSON string escapes.
fn quoted_key(input: &str) -> Option<(String, &str)> {
    let mut key = String::new();
    let mut chars = input.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some((key, chars.as_str())),
            '\\' => {
                let next = chars.next()?;
                if !matches!(next, '"' | '\\') {
                    key.push('\\');
                }
                key.push(next);
            }
            _ => key.push(c),
        }
    }
    None
}

impl Node {
    fn key(&self, name: &str) -> Option<&Node> {
        let Self::Object(fields) = self else {
            return None;
        };
        fields.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    fn index(&self, i: i64) -> Option<&Node> {
        let Self::Array(items) = self else {
            return None;
        };
        let offset = usize::try_from(i.unsigned_abs()).ok()?;
        items.get(if i < 0 {
            items.len().checked_sub(offset)?
        } else {
            offset
        })
    }

    fn pointer(&self, path: &str) -> Option<&Node> {
        path.split('/').try_fold(self, |node, part| match node {
            Self::Object(_) => {
                if part.split('~').skip(1).any(|x| !x.starts_with(['0', '1'])) {
                    return None;
                }
                node.key(&part.replace("~1", "/").replace("~0", "~"))
            }
            Self::Array(items)
                if part == "0"
                    || (!part.starts_with('0') && part.bytes().all(|b| b.is_ascii_digit())) =>
            {
                items.get(part.parse::<usize>().ok()?)
            }
            _ => None,
        })
    }

    pub fn lookup(&self, path: &Value) -> Result<Option<&Node>> {
        let path = match path {
            Value::TinyInt(i) => return Ok(self.index(i64::from(*i))),
            Value::SmallInt(i) => return Ok(self.index(i64::from(*i))),
            Value::Int(i) => return Ok(self.index(i64::from(*i))),
            Value::BigInt(i) => return Ok(self.index(*i)),
            Value::Text(s) => s.as_str(),
            _ => return Err("expected JSON key, path or index".into()),
        };
        self.lookup_key(path)
    }
    pub fn lookup_key(&self, path: &str) -> Result<Option<&Node>> {
        if path.is_empty() {
            return Ok(Some(self));
        }
        if let Some(ptr) = path.strip_prefix('/') {
            return Ok(self.pointer(ptr));
        }
        let Some(mut rest) = path.strip_prefix('$') else {
            return Ok(self.key(path));
        };
        let mut node = Some(self);
        // Check the entire path, including any suffix after a missing member.
        while !rest.is_empty() {
            let invalid = || format!("JSON path error near '{rest}'");
            if let Some(key) = rest.strip_prefix('.') {
                if let Some(quoted) = key.strip_prefix('"') {
                    let (name, tail) = quoted_key(quoted).ok_or_else(invalid)?;
                    node = node.and_then(|n| n.key(&name));
                    rest = tail;
                } else {
                    let end = key.find(['.', '[']).unwrap_or(key.len());
                    let name = &key[..end];
                    if name.is_empty() || name.starts_with('*') {
                        return Err(invalid());
                    }
                    node = node.and_then(|n| n.key(name));
                    rest = &key[end..];
                }
            } else if let Some((index, tail)) =
                rest.strip_prefix('[').and_then(|x| x.split_once(']'))
            {
                if index == "#" {
                    node = None;
                } else {
                    let index = if index.starts_with("#-") {
                        &index[1..]
                    } else {
                        index
                    };
                    let digits = index.strip_prefix('-').unwrap_or(index);
                    if digits.len() > 19 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(invalid());
                    }
                    let i = index.parse().map_err(|_| invalid())?;
                    node = node.and_then(|n| n.index(i));
                }
                rest = tail;
            } else {
                return Err(invalid());
            }
        }
        Ok(node)
    }
}

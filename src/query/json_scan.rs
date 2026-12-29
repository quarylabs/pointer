use super::{Catalog, Output, Parser, Result, Table, Token, Type, Value};
use crate::{Session, json::Node};
use std::collections::{HashMap, HashSet};

const MAX_BYTES: usize = 256 * 1024;
const MAX_FIELDS: usize = 1024;
const INVALID: &str = "Invalid Input Error: invalid JSON fixture";

fn fixture_name(path: &str) -> Result<&str> {
    let name = path
        .strip_prefix("{DATA_DIR}/json/")
        .or_else(|| path.strip_prefix("data/json/"))
        .ok_or("expected JSON fixture path")?;
    if ![".json", ".ndjson", ".jsonl"]
        .iter()
        .any(|ext| name.ends_with(ext))
        || name.split('/').any(|part| {
            part.is_empty()
                || part.starts_with('.')
                || !part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._- ".contains(&b))
        })
    {
        return Err("invalid JSON fixture path".into());
    }
    Ok(name)
}

impl Session {
    /// Only the supplied UTF-8 contents are visible. Names are logical fixture
    /// paths, never opened or resolved against the host filesystem.
    pub fn with_json_fixtures(
        fixtures: impl IntoIterator<Item = (String, String)>,
    ) -> Result<Self> {
        let mut catalog = Catalog::default();
        let entries = std::sync::Arc::make_mut(&mut catalog.json_fixtures);
        for (path, text) in fixtures {
            if text.len() > MAX_BYTES {
                return Err("JSON fixture too large".into());
            }
            if entries
                .insert(fixture_name(&path)?.to_owned(), text)
                .is_some()
            {
                return Err("duplicate JSON fixture".into());
            }
        }
        Ok(Self {
            committed: std::sync::Arc::new(std::sync::Mutex::new(catalog)),
            ..Self::default()
        })
    }
}

pub(super) struct Scan {
    pub(super) function: &'static str,
    name: String,
    threshold: usize,
    columns: Vec<(String, Type)>,
    ignore_errors: bool,
}

impl Scan {
    pub(super) fn parse(p: &mut Parser) -> Result<Option<Self>> {
        let Some(function) = [
            "read_json",
            "read_json_auto",
            "read_ndjson",
            "read_ndjson_auto",
        ]
        .into_iter()
        .find(|f| p.function(f)) else {
            return Ok(None);
        };
        let Some(Token::SingleQuotedString(path)) = p.tokens.next() else {
            return Err("expected literal JSON path".into());
        };
        let mut scan = Self {
            function,
            name: fixture_name(&path)?.into(),
            threshold: 200,
            columns: vec![],
            ignore_errors: false,
        };
        let mut seen = HashSet::new();
        while p.eat(Token::Comma) {
            let option = p.ident()?;
            if !seen.insert(option.clone()) {
                return Err("duplicate JSON option".into());
            }
            p.expect(Token::Eq)?;
            match option.as_str() {
                "map_inference_threshold" => {
                    let negative = p.eat(Token::Minus);
                    let Some(Token::Number(n, _)) = p.tokens.next() else {
                        return Err("expected threshold".into());
                    };
                    scan.threshold = match (negative, n.as_str()) {
                        (true, "1") => usize::MAX,
                        (true, _) => return Err("invalid threshold".into()),
                        _ => n.parse().map_err(|_| "invalid threshold")?,
                    }
                }
                "ignore_errors" => {
                    scan.ignore_errors = p.keyword("true");
                    if !scan.ignore_errors {
                        p.require("false")?
                    }
                }
                "columns" => {
                    p.expect(Token::LBrace)?;
                    loop {
                        let key = match p.tokens.next() {
                            Some(Token::SingleQuotedString(s)) => s,
                            Some(Token::Word(w)) => w.value,
                            _ => return Err("expected JSON column name".into()),
                        };
                        p.expect(Token::Colon)?;
                        if p.keyword("null") {
                            return Err("Binder Error: column type cannot be NULL".into());
                        }
                        let Some(Token::SingleQuotedString(ty)) = p.tokens.next() else {
                            return Err("expected literal JSON column type".into());
                        };
                        if scan.columns.len() >= MAX_FIELDS
                            || scan
                                .columns
                                .iter()
                                .any(|(k, _)| k.eq_ignore_ascii_case(&key))
                        {
                            return Err("too many or duplicate JSON columns".into());
                        }
                        scan.columns.push((key, Type::parse(&ty)?));
                        if !p.eat(Token::Comma) {
                            break;
                        }
                    }
                    p.expect(Token::RBrace)?;
                }
                _ => return Err(format!("unsupported JSON option {option}")),
            }
        }
        p.expect(Token::RParen)?;
        Ok(Some(scan))
    }

    pub(super) fn read(self, catalog: &Catalog) -> Result<(Table, Vec<Shape>)> {
        let text = catalog
            .json_fixtures
            .get(&self.name)
            .ok_or("JSON fixture not registered")?;
        let lines = self.function.starts_with("read_ndjson");
        let nodes = if !lines && let Ok(value) = Node::parse(text) {
            match value {
                Node::Array(items) => items,
                value => vec![value],
            }
        } else {
            text.lines()
                .filter(|s| !s.trim().is_empty())
                .map(|line| Node::parse(line).map_err(|_| INVALID))
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut budget = Budget::default();
        for node in &nodes {
            validate(node, 0)?
        }
        let mut records = nodes.iter().any(|n| matches!(n, Node::Object(_)));
        let columns = if self.columns.is_empty() {
            let samples = nodes.iter().collect::<Vec<_>>();
            match infer(&samples, self.threshold, &mut budget)? {
                Shape::Struct(fields) => fields,
                shape => {
                    records = false;
                    vec![("json".into(), shape)]
                }
            }
        } else {
            records |= self.columns.len() > 1;
            self.columns
                .into_iter()
                .map(|(key, ty)| (key, Shape::Scalar(ty)))
                .collect()
        };
        let mut data = Output {
            names: columns
                .iter()
                .map(|(k, _)| k.to_ascii_lowercase())
                .collect(),
            rows: vec![],
        };
        for node in &nodes {
            let mut row = vec![];
            for (key, shape) in &columns {
                let value = if records {
                    match node {
                        Node::Object(fields) => lookup(fields, key),
                        Node::Null => &Node::Null,
                        _ if self.ignore_errors => &Node::Null,
                        _ => return Err(INVALID.into()),
                    }
                } else {
                    node
                };
                row.push(shape.convert(value, &mut budget, self.ignore_errors)?);
            }
            data.rows.push(row);
        }
        let table = Table {
            types: columns.iter().map(|(_, s)| s.ty()).collect(),
            data,
        };
        Ok((table, columns.into_iter().map(|(_, shape)| shape).collect()))
    }
}

fn validate(n: &Node, depth: usize) -> Result<()> {
    if depth > 32 {
        return Err("JSON scan depth limit".into());
    }
    match n {
        Node::Object(fields) => {
            if fields.len() > MAX_FIELDS {
                return Err("too many JSON fields".into());
            }
            let mut keys = HashSet::new();
            for (k, v) in fields {
                if !keys.insert(k.to_ascii_lowercase()) {
                    return Err("Invalid Input Error: duplicate JSON key".into());
                }
                validate(v, depth + 1)?;
            }
        }
        Node::Array(items) => {
            for item in items {
                validate(item, depth + 1)?
            }
        }
        _ => {}
    }
    Ok(())
}

fn lookup<'a>(fields: &'a [(String, Node)], key: &str) -> &'a Node {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map_or(&Node::Null, |(_, v)| v)
}

// Sparse objects can expand into many more cells than there are input nodes.
// Also charge re-inference when testing candidate map values.
#[derive(Default)]
struct Budget {
    work: usize,
    key_bytes: usize,
}
impl Budget {
    fn charge(&mut self, n: usize, bytes: usize) -> Result<()> {
        self.work += n;
        self.key_bytes += bytes;
        if self.work > 250_000 || self.key_bytes > 4 * 1024 * 1024 {
            return Err("JSON scan expansion limit".into());
        }
        Ok(())
    }
}

pub(crate) enum Shape {
    Scalar(Type),
    List(Box<Shape>),
    Struct(Vec<(String, Shape)>),
    Map(Box<Shape>),
}

impl Shape {
    pub(crate) fn field_type(&self, name: &str) -> Result<Type> {
        match self {
            Self::Struct(fields) => fields
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, shape)| shape.ty())
                .ok_or_else(|| format!("unknown struct field {name}")),
            Self::Map(item) => Ok(item.ty()),
            _ => Err("expected struct or map".into()),
        }
    }

    fn ty(&self) -> Type {
        match self {
            Self::Scalar(t) => *t,
            Self::List(_) => Type::List,
            Self::Struct(_) => Type::Struct,
            Self::Map(_) => Type::Map,
        }
    }

    fn convert(&self, node: &Node, budget: &mut Budget, ignore: bool) -> Result<Value> {
        budget.charge(1, 0)?;
        Ok(match (self, node) {
            (_, Node::Null) => Value::Null,
            (Self::Scalar(Type::Json), _) => Value::Json(node.to_string()),
            (Self::Scalar(ty), _) => {
                let v = match node {
                    Node::Bool(b) => Value::Bool(*b),
                    Node::String(s) => Value::Text(s.clone()),
                    Node::Number(n) => number(n)?,
                    _ => Value::Text(node.to_string()),
                };
                match v.cast(*ty) {
                    Ok(v) => v,
                    Err(_) if ignore => Value::Null,
                    Err(_) => return Err(INVALID.into()),
                }
            }
            (Self::List(item), Node::Array(items)) => Value::List(
                items
                    .iter()
                    .map(|v| item.convert(v, budget, ignore))
                    .collect::<Result<_>>()?,
            ),
            (Self::Struct(schema), Node::Object(fields)) => {
                let mut out = vec![];
                for (k, s) in schema {
                    budget.charge(0, k.len())?;
                    out.push((k.clone(), s.convert(lookup(fields, k), budget, ignore)?));
                }
                Value::Struct(out)
            }
            (Self::Map(item), Node::Object(fields)) => {
                let mut out = vec![];
                for (k, v) in fields {
                    budget.charge(0, k.len())?;
                    out.push((k.clone(), item.convert(v, budget, ignore)?));
                }
                Value::Map(out)
            }
            _ => return Err(INVALID.into()),
        })
    }
}

fn number(token: &str) -> Result<Value> {
    match token {
        "NaN" => Ok(Value::Real(f64::NAN)),
        "Infinity" => Ok(Value::Real(f64::INFINITY)),
        "-Infinity" => Ok(Value::Real(f64::NEG_INFINITY)),
        _ => Value::number(token),
    }
}

fn infer(samples: &[&Node], threshold: usize, budget: &mut Budget) -> Result<Shape> {
    budget.charge(samples.len(), 0)?;
    let mut ty = Type::Null;
    for n in samples {
        let next = match n {
            Node::Null => continue,
            Node::String(_) => Type::Text,
            Node::Bool(_) => Type::Bool,
            Node::Number(s) => number(s)?.ty().common(Type::BigInt),
            Node::Object(_) => Type::Struct,
            Node::Array(_) => Type::List,
        };
        ty = ty.common(next);
        if ty == Type::Mixed {
            return Ok(Shape::Scalar(Type::Json));
        }
    }
    if ty == Type::List {
        let mut children = vec![];
        for n in samples {
            if let Node::Array(a) = n {
                children.extend(a)
            }
        }
        return Ok(Shape::List(Box::new(infer(&children, threshold, budget)?)));
    }
    if ty != Type::Struct {
        return Ok(Shape::Scalar(ty));
    }
    let mut indices = HashMap::new();
    let mut names = HashSet::new();
    let mut groups: Vec<(&String, Vec<&Node>)> = vec![];
    let mut objects = 0;
    let mut values = vec![];
    for n in samples {
        if let Node::Object(fields) = n {
            objects += 1;
            for (key, v) in fields {
                if !indices.contains_key(key.as_str()) && !names.insert(key.to_ascii_lowercase()) {
                    return Err("ambiguous JSON fields".into());
                }
                let idx = *indices.entry(key.as_str()).or_insert_with(|| {
                    groups.push((key, vec![]));
                    groups.len() - 1
                });
                groups[idx].1.push(v);
                values.push(v);
            }
        }
    }
    if groups.len() > MAX_FIELDS {
        return Err("too many inferred JSON fields".into());
    }
    if groups.is_empty() {
        return Ok(Shape::Map(Box::new(Shape::Scalar(Type::Json))));
    }
    let sparse = values.len() * 10 < objects * groups.len();
    if threshold == usize::MAX && indices.contains_key("") {
        return Ok(Shape::Scalar(Type::Json));
    }
    if indices.contains_key("") || (threshold != usize::MAX && sparse) {
        return Ok(Shape::Map(Box::new(infer(&values, threshold, budget)?)));
    }
    let mut fields = vec![];
    for (k, group) in groups {
        budget.charge(1, k.len())?;
        fields.push((k.clone(), infer(&group, threshold, budget)?));
    }
    if fields.len() >= threshold {
        if fields.len() == 1 {
            if fields[0].1.ty() != Type::Json {
                return Ok(Shape::Map(Box::new(fields.pop().unwrap().1)));
            }
        } else {
            let merged = infer(&values, threshold, budget)?;
            let scores = fields
                .iter()
                .map(|(_, field)| similarity(&merged, field))
                .sum::<Option<f64>>();
            if scores.is_some_and(|total| total >= 0.8 * fields.len() as f64) {
                return Ok(Shape::Map(Box::new(merged)));
            }
        }
    }
    Ok(Shape::Struct(fields))
}

// DuckDB tests the candidate MAP value against each field. Missing members
// reduce the score; an incompatible nested shape rules out the entire map.
fn similarity(merged: &Shape, field: &Shape) -> Option<f64> {
    use Shape::*;
    match (merged, field) {
        (Scalar(Type::Null), _) | (_, Scalar(Type::Null)) => Some(1.0),
        (Scalar(Type::Json), _) => None,
        (_, Scalar(Type::Json)) => Some(1.0),
        (Scalar(_), Scalar(_)) => Some(1.0),
        (List(a), List(b)) | (Map(a), Map(b)) => similarity(a, b),
        (Struct(a), Struct(b)) => {
            let mut score = 0.0;
            for (name, s) in b {
                let (_, child) = a.iter().find(|(k, _)| k == name)?;
                score += similarity(child, s)?;
            }
            Some(score / a.len() as f64)
        }
        (Map(item), Struct(fields)) | (Struct(fields), Map(item)) => {
            let mut score = 0.0;
            for (_, child) in fields {
                score += if matches!(merged, Map(_)) {
                    similarity(item, child)?
                } else {
                    similarity(child, item)?
                };
            }
            Some(score / fields.len() as f64)
        }
        _ => None,
    }
}

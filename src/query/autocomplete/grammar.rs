//! Recognize prefixes of DuckDB's PEG. At the cursor, visiting a terminal
//! contributes a possible completion instead of consuming a token.
use regex::Regex;
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

type Name = &'static str;
enum Node {
    Literal(Name),
    List(Box<Node>),
    Rule(Name),
    Sequence(Vec<Node>),
    Choice(Vec<Node>),
    Repeat(Box<Node>, char),
}

fn parse(tokens: &mut &[Name]) -> Node {
    let mut alternatives = vec![];
    loop {
        let mut sequence = vec![];
        while let Some((&token, rest)) = tokens.split_first() {
            if matches!(token, ")" | "/") {
                break;
            }
            *tokens = rest;
            let mut node = match token {
                "(" | "Parens(" | "List(" => {
                    let inner = parse(tokens);
                    assert_eq!(tokens[0], ")");
                    *tokens = &tokens[1..];
                    match token {
                        "Parens(" => {
                            Node::Sequence(vec![Node::Literal("("), inner, Node::Literal(")")])
                        }
                        "List(" => Node::List(Box::new(inner)),
                        _ => inner,
                    }
                }
                t if t.starts_with('\'') => Node::Literal(&t[1..t.len() - 1]),
                _ => Node::Rule(token),
            };
            if let Some((&op @ ("*" | "+" | "?"), rest)) = tokens.split_first() {
                node = Node::Repeat(Box::new(node), op.chars().next().unwrap());
                *tokens = rest;
            }
            sequence.push(node);
        }
        assert!(!sequence.is_empty());
        alternatives.push(if sequence.len() == 1 {
            sequence.pop().unwrap()
        } else {
            Node::Sequence(sequence)
        });
        if tokens.first() != Some(&"/") {
            break;
        }
        *tokens = &tokens[1..];
    }
    if alternatives.len() == 1 {
        alternatives.pop().unwrap()
    } else {
        Node::Choice(alternatives)
    }
}

struct Grammar {
    rules: HashMap<Name, Node>,
    categories: HashMap<String, HashSet<Name>>,
}
static GRAMMAR: LazyLock<Grammar> = LazyLock::new(|| {
    let mut rules = HashMap::new();
    let mut categories: HashMap<String, HashSet<Name>> = HashMap::new();
    let lexer = Regex::new(r"'[^']*'|Parens\(|List\(|\w+|\S").unwrap();
    let mut bodies: Vec<(Name, Vec<Name>)> = vec![];
    for line in include_str!("inlined_grammar.gram").lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let body = if let Some((name, body)) = line.split_once("<-") {
            bodies.push((name.trim(), vec![]));
            body
        } else {
            line
        };
        let (name, tokens) = bodies.last_mut().unwrap();
        if matches!(
            *name,
            "%whitespace"
                | "List(D)"
                | "Parens(D)"
                | "NumberLiteral"
                | "StringLiteral"
                | "DottedName"
                | "PlainIdentifier"
                | "QuotedIdentifier"
        ) {
            continue;
        }
        tokens.extend(lexer.find_iter(body).map(|m| m.as_str()));
    }
    for (name, tokens) in bodies {
        if tokens.is_empty() {
            continue;
        }
        if matches!(
            name,
            "BareLabelKeyword"
                | "UnreservedKeyword"
                | "ColumnNameKeyword"
                | "TypeNameKeyword"
                | "FuncNameKeyword"
                | "ReservedKeyword"
        ) {
            for t in tokens.iter().filter(|t| t.starts_with('\'')) {
                categories
                    .entry(t.trim_matches('\'').to_ascii_lowercase())
                    .or_default()
                    .insert(name);
            }
        }
        let mut input = &tokens[..];
        let node = parse(&mut input);
        assert!(input.is_empty(), "{name}");
        rules.insert(name, node);
    }
    // The pinned CLI accepts bare expressions as a final statement
    // alternative, but suppresses their suggestions (shell_grammar_extension.cpp).
    rules.insert(
        "ExpressionAlias",
        Node::Choice(vec![
            Node::Rule("ColIdExpression"),
            Node::Rule("ExpressionAsCollabel"),
            Node::Rule("Expression"),
        ]),
    );
    rules.insert(
        "ExpressionStatement",
        Node::List(Box::new(Node::Rule("ExpressionAlias"))),
    );
    Grammar { rules, categories }
});

pub(super) fn keyword(word: &str) -> bool {
    GRAMMAR.categories.contains_key(&word.to_ascii_lowercase())
}

fn identifier_kind(name: Name) -> Option<Name> {
    Some(match name.strip_prefix("Reserved").unwrap_or(name) {
        "CatalogName" => "catalog",
        "SchemaName" => "schema",
        "TableName" => "table",
        "ColumnName" => "column",
        "FunctionName" => "scalar_function",
        "TableFunctionName" => "table_function",
        "PragmaName" => "pragma_function",
        "SettingName" => "setting",
        "TypeName" => "type",
        "Identifier" | "IndexName" | "SequenceName" | "BareColLabel" | "CopyOptionName"
        | "Keyword" => "",
        _ => return None,
    })
}

fn identifier(name: Name, kind: Name, token: &str, highlight: bool) -> bool {
    if token.starts_with('\'') {
        return kind == "table";
    }
    if highlight && token.ends_with('\'') {
        return false; // prefixed string literal
    }
    if !token.starts_with(|c: char| {
        (highlight && !c.is_ascii()) || c.is_alphabetic() || matches!(c, '_' | '"' | '`')
    }) {
        return false;
    }
    if name.starts_with("Reserved") || name == "CopyOptionName" {
        return true;
    }
    let Some(categories) = GRAMMAR.categories.get(&token.to_ascii_lowercase()) else {
        return true;
    };
    if name == "BareColLabel" {
        return categories.contains("BareLabelKeyword");
    }
    categories.contains("UnreservedKeyword")
        || categories.contains(match kind {
            "type" => "TypeNameKeyword",
            "scalar_function" | "table_function" => "FuncNameKeyword",
            _ => "ColumnNameKeyword",
        })
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(super) enum Expected {
    Literal(Name),
    Names(Name),
}

#[derive(Default)]
struct Matcher<'a> {
    tokens: &'a [&'a str],
    labels: Option<&'a mut [Name]>,
    heads: HashMap<(Name, usize), Name>,
    memo: HashMap<(Name, usize), Option<usize>>,
    seen: HashSet<Expected>,
    expected: Vec<Expected>,
}
impl Matcher<'_> {
    fn add(&mut self, item: Expected) {
        if self.seen.insert(item) {
            self.expected.push(item)
        }
    }
    fn rule(&mut self, name: Name, i: usize, depth: usize) -> Option<usize> {
        let token = self.tokens.get(i).copied();
        let matched = if let Some(kind) = identifier_kind(name) {
            if token.is_none() && !kind.is_empty() {
                self.add(Expected::Names(kind))
            }
            if !identifier(name, kind, token?, self.labels.is_some()) {
                return None;
            }
            // DuckDB labels identifiers as they match, even if a later
            // terminal fails (in particular for incomplete statements).
            if let Some(labels) = &mut self.labels
                && name != "ReservedKeyword"
            {
                labels[i] = match kind {
                    "catalog" => "CATALOG_NAME",
                    "schema" => "SCHEMA_NAME",
                    "table" => "TABLE_NAME",
                    "column" => "COLUMN_NAME",
                    "type" => "TYPE_NAME",
                    "scalar_function" => "SCALAR_FUNCTION",
                    "table_function" => "TABLE_FUNCTION",
                    "pragma_function" => "PRAGMA_FUNCTION",
                    "setting" => "SETTING_NAME",
                    _ => "IDENTIFIER",
                };
            }
            true
        } else {
            match name {
                "NumberLiteral" if self.labels.is_some() => {
                    // The lexer already checked digit separators and signs.
                    // Like DuckDB, reject extra dots or exponents, not large values.
                    let mut parts = token?.split(['e', 'E']);
                    self.labels.as_ref()?.get(i) == Some(&"NUMBER_LITERAL")
                        && parts.next()?.matches('.').count() <= 1
                        && !parts.next().is_some_and(|exponent| exponent.contains('.'))
                        && parts.next().is_none()
                }
                "NumberLiteral" => token?.parse::<f64>().is_ok(),
                "StringLiteral" if self.labels.is_some() => {
                    self.labels.as_ref()?.get(i) == Some(&"STRING_LITERAL")
                }
                "StringLiteral" => {
                    token?.starts_with('\'') || token?.starts_with('$') && token?.len() > 1
                }
                "OperatorLiteral" | "AnyOperatorLiteral" => {
                    let t = token?;
                    t.chars().all(|c| "-+*/%<>=!~&|^@".contains(c))
                        && (name == "AnyOperatorLiteral"
                            || !matches!(
                                t,
                                "=" | "<"
                                    | ">"
                                    | "~"
                                    | "->"
                                    | "<="
                                    | ">="
                                    | "!="
                                    | "=="
                                    | "<>"
                                    | "~~"
                                    | "~*"
                                    | "!~"
                                    | "~~*"
                                    | "~~~"
                                    | "!~~"
                                    | "!~*"
                                    | "!~~*"
                            ))
                }
                "DottedName" | "EndOfInput" => false,
                "ShowDeprecatedQualifiedTableName" | "ShowDeprecatedSelect" => false,
                _ => {
                    if let Some(result) = self.memo.get(&(name, i)) {
                        if let Some(labels) = &mut self.labels
                            && let Some(&label) = self.heads.get(&(name, i))
                        {
                            labels[i] = label;
                        }
                        return *result;
                    }
                    if self.memo.len() >= 100_000 {
                        return None;
                    }
                    self.memo.insert((name, i), None);
                    let result = self.walk(&GRAMMAR.rules[name], i, depth + 1);
                    // A speculative match may relabel the first identifier
                    // before a cached alternative wins (e.g. named arguments).
                    if let Some(labels) = &self.labels
                        && result.is_some_and(|end| end > i)
                    {
                        self.heads.insert((name, i), labels[i]);
                    }
                    self.memo.insert((name, i), result);
                    return result;
                }
            }
        };
        matched.then_some(i + 1)
    }
    fn walk(&mut self, node: &Node, mut i: usize, depth: usize) -> Option<usize> {
        if depth > 384 {
            return None;
        }
        match node {
            Node::Literal(word) => {
                if i == self.tokens.len() {
                    self.add(Expected::Literal(word));
                    return None;
                }
                self.tokens[i].eq_ignore_ascii_case(word).then_some(i + 1)
            }
            Node::Rule(name) => self.rule(name, i, depth),
            Node::Choice(nodes) => nodes.iter().find_map(|n| self.walk(n, i, depth + 1)),
            Node::Sequence(nodes) => {
                for n in nodes {
                    i = self.walk(n, i, depth + 1)?
                }
                Some(i)
            }
            Node::Repeat(n, op) => {
                let start = i;
                while let Some(end) = self.walk(n, i, depth + 1) {
                    if end == i {
                        break;
                    }
                    i = end;
                    if *op == '?' {
                        break;
                    }
                }
                (*op != '+' || start != i).then_some(i)
            }
            Node::List(n) => {
                i = self.walk(n, i, depth + 1)?;
                loop {
                    if i == self.tokens.len() {
                        self.add(Expected::Literal(","))
                    }
                    if self.tokens.get(i) != Some(&",") {
                        break;
                    }
                    i += 1;
                    let Some(end) = self.walk(n, i, depth + 1) else {
                        break;
                    };
                    i = end;
                }
                Some(i)
            }
        }
    }
}

pub(super) fn expected(tokens: &[&str]) -> Vec<Expected> {
    let mut matcher = Matcher {
        tokens,
        ..Default::default()
    };
    matcher.rule("Program", 0, 0);
    if !tokens.is_empty() && matcher.memo.get(&("Statement", 0)) == Some(&None) {
        let n = matcher.expected.len();
        let end = matcher.rule("ExpressionStatement", 0, 0);
        matcher.expected.truncate(n);
        if end == Some(tokens.len()) {
            matcher.add(Expected::Literal(";"))
        }
    }
    matcher.expected
}

// Highlight the engine grammar, without the shell-only expression fallback.
pub(super) fn annotate(tokens: &[&str], labels: &mut [Name]) {
    let mut matcher = Matcher {
        tokens,
        labels: Some(labels),
        ..Default::default()
    };
    matcher.rule("Program", 0, 0);
}

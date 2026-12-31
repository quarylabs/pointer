//! Native completion for partial SQL, adapted from DuckDB's autocomplete_core.cpp
//! and sql_autocomplete.cpp (see LICENSE.duckdb and autocomplete/README.md).
mod grammar;
use super::{Catalog, Expr, Output, Parser, Result, Table, Token, Type, Value};
use grammar::Expected;
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};

pub(super) struct Arguments {
    sql: Expr,
    fuzzy: usize,
    exact: usize,
}

impl Parser {
    pub(super) fn autocomplete_args(&mut self) -> Result<Arguments> {
        let mut args = Arguments {
            sql: self.expr(0, 0)?,
            fuzzy: 20,
            exact: 100,
        };
        let mut seen = HashSet::new();
        while self.eat(Token::Comma) {
            let key = self.ident()?;
            if !seen.insert(key.clone()) {
                return Err(format!("duplicate parameter {key}"));
            }
            if !self.eat(Token::Eq) && !self.eat(Token::Assignment) {
                self.expect(Token::RArrow)?
            }
            let count = self.nonnegative_integer()?;
            match key.as_str() {
                "max_suggestion_count" => args.fuzzy = count,
                "max_exact_suggestion_count" => args.exact = count,
                // Pointer never enumerates the filesystem.
                "max_file_suggestion_count" => {}
                _ => return Err(format!("unknown sql_auto_complete parameter {key}")),
            }
        }
        self.expect(Token::RParen)?;
        Ok(args)
    }
}

fn tokenize(sql: &str) -> Option<(Vec<&str>, &str, usize)> {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"(?sx)
        \A(?:\s+|--[^\n]*(?:\n|$)|/\*|
        '(?:''|[^'])*'|"(?: "" |[^"])*"|`(?:``|[^`])*`|
        (?P<tag>\$\w*\$)|(?P<prefix>\$$|[\pL_][\w$]*|(?:\d+\.?\d*|\.\d+)(?:[eE][-+]?\d+)?)|
        ::|:=|(?P<op>[-+*/%<>=!~&|^@]+)|.)"#,
        )
        .unwrap()
    });
    let mut tokens = vec![];
    let mut rest = sql;
    while !rest.is_empty() {
        if tokens.len() >= 4096 {
            return None;
        }
        let m = TOKEN.captures(rest)?;
        let t = m.get(0)?.as_str();
        let start = sql.len() - rest.len();
        rest = &rest[t.len()..];
        if m.name("tag").is_some() {
            let end = rest.find(t)? + t.len();
            rest = &rest[end..];
            tokens.push(&sql[start..sql.len() - rest.len()]);
        } else if t == "/*" {
            let mut depth = 1;
            while depth != 0 {
                let pos = rest.find(['*', '/'])?;
                rest = &rest[pos..];
                if rest.starts_with("/*") {
                    depth += 1;
                    rest = &rest[2..]
                } else if rest.starts_with("*/") {
                    depth -= 1;
                    rest = &rest[2..]
                } else {
                    rest = &rest[1..]
                }
            }
        } else if t.starts_with("--") {
            if !t.ends_with('\n') {
                return None;
            }
        } else if t == ";" {
            tokens.clear()
        } else if t == "'" {
            return None;
        } else if t == "\"" || t == "`" || rest.is_empty() && m.name("prefix").is_some() {
            return Some((tokens, &sql[start..], start));
        } else if !t.trim().is_empty() {
            tokens.push(t);
            if rest.is_empty() && m.name("op").is_some() {
                return Some((tokens, "", 0));
            }
        }
    }
    Some((tokens, "", sql.len()))
}

// DuckDB's byte-wise SimilarityScore uses a substitution cost of three.
fn distance(word: &[u8], prefix: &[u8]) -> usize {
    let word = &word[..word.len().min(prefix.len())];
    let mut row: Vec<_> = (0..=word.len()).collect();
    for (i, &a) in prefix.iter().enumerate() {
        let mut diagonal = i;
        row[0] = i + 1;
        for (j, &b) in word.iter().enumerate() {
            let next = (row[j].min(row[j + 1]) + 1).min(diagonal + if a == b { 0 } else { 3 });
            diagonal = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[word.len()]
}

fn quote(name: &str) -> String {
    if grammar::keyword(name)
        || name.is_empty()
        || name
            .bytes()
            .enumerate()
            .any(|(i, c)| !(c.is_ascii_alphabetic() || c == b'_' || i > 0 && c.is_ascii_digit()))
        || name.starts_with('_') && name.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
    {
        format!("\"{}\"", name.replace('"', "\"\""))
    } else {
        name.into()
    }
}

struct Candidate<'a> {
    name: &'a str,
    kind: &'static str,
    extra: &'static str,
    bonus: usize,
}

impl Catalog {
    fn candidates(&self, expected: Vec<Expected>) -> Vec<Candidate<'_>> {
        let mut entries = vec![];
        for item in expected {
            let kind = match item {
                Expected::Literal(name) => {
                    entries.push(Candidate {
                        name,
                        kind: "keyword",
                        extra: if matches!(name, "(" | ".") { "" } else { " " },
                        bonus: usize::from(name == "TABLE"),
                    });
                    continue;
                }
                Expected::Names(kind) => kind,
            };
            let others = self.scope.iter().flat_map(|scope| scope.others.values());
            for table in std::iter::once(self)
                .chain(others)
                .flat_map(|db| db.tables.values())
            {
                if kind == "table" {
                    entries.push(Candidate {
                        name: &table.display_name,
                        kind,
                        extra: "",
                        bonus: 1,
                    });
                } else if kind == "column" {
                    for name in &table.column_names {
                        entries.push(Candidate {
                            name,
                            kind,
                            extra: "",
                            bonus: 3,
                        });
                    }
                }
            }
            for line in include_str!("autocomplete/catalog.txt").lines() {
                let (category, name) = line.split_once(' ').unwrap();
                if category == kind
                    || kind == "table" && category == "table_function"
                    || kind == "column"
                        && category == "scalar_function"
                        && !name.starts_with(|c: char| c.is_ascii_punctuation() && c != '_')
                {
                    entries.push(Candidate {
                        name,
                        kind,
                        extra: if matches!(kind, "catalog" | "schema") {
                            "."
                        } else {
                            ""
                        },
                        bonus: 0,
                    });
                }
            }
        }
        entries
    }

    fn suggestions(&self, sql: &str, fuzzy: usize, exact: usize) -> Vec<crate::Row> {
        let Some((tokens, prefix, start)) = tokenize(sql) else {
            return vec![];
        };
        if prefix.len() > 1024 {
            return vec![];
        }
        let upper = prefix.to_ascii_uppercase();
        let mut seen = HashSet::new();
        let mut ranked = vec![];
        for c in self.candidates(grammar::expected(&tokens)) {
            let raw = format!("{}{}", c.name, c.extra);
            let key = raw.to_ascii_uppercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            let mut score = distance(key.as_bytes(), upper.as_bytes());
            let mut rank = 10 - c.bonus;
            if !key.contains(&upper) {
                rank += 10
            } else if matches!(
                c.kind,
                "scalar_function" | "table_function" | "pragma_function" | "setting"
            ) && !raw.contains(prefix)
            {
                score += 1
            }
            ranked.push((rank + score, key, score, c));
        }
        ranked.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let lower = prefix.to_ascii_lowercase();
        ranked
            .into_iter()
            .take(fuzzy.max(exact).max(1))
            .enumerate()
            .take_while(|(i, (rank, key, _, _))| {
                (*i == 0 || *rank <= 999) && (*i <= fuzzy || key.starts_with(&upper))
            })
            .map(|(_, (_, _, score, c))| {
                let mut text = match c.kind {
                    "keyword" | "type" if prefix == lower => c.name.to_ascii_lowercase(),
                    "keyword" | "type" if prefix == upper => c.name.to_ascii_uppercase(),
                    "keyword" | "type" => c.name.into(),
                    _ => quote(c.name),
                };
                text.push_str(c.extra);
                vec![
                    Value::Text(text),
                    Value::Int(start as i32),
                    Value::Text(c.kind.into()),
                    Value::BigInt(score as i64),
                    if c.extra.is_empty() {
                        Value::Null
                    } else {
                        Value::Text(c.extra.into())
                    },
                ]
            })
            .collect()
    }

    pub(super) fn autocomplete(&self, mut args: Arguments) -> Result<Table> {
        args.sql.bind(&[], &[])?;
        let rows = if self.schema_only {
            vec![]
        } else {
            match args.sql.eval(&[])? {
                Value::Text(sql) => self.suggestions(&sql, args.fuzzy, args.exact),
                Value::Null => {
                    return Err("sql_auto_complete first parameter cannot be NULL".into());
                }
                _ => return Err("sql_auto_complete requires VARCHAR".into()),
            }
        };
        Ok(Table {
            types: vec![Type::Text, Type::Int, Type::Text, Type::BigInt, Type::Text],
            data: Output {
                names: [
                    "suggestion",
                    "suggestion_start",
                    "suggestion_type",
                    "suggestion_score",
                    "extra_char",
                ]
                .map(String::from)
                .to_vec(),
                rows,
            },
        })
    }
}

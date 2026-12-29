//! Source-preserving highlighting, adapted from DuckDB's PEG base_tokenizer.cpp
//! and highlight_tokenizer.cpp (see LICENSE.duckdb). Unlike completion, keep
//! comments, statement boundaries and unfinished tokens.
use super::{Catalog, Expr, Output, Result, Table, Token, Type, Value, grammar};

const OPERATORS: &[u8] = b"+-*/%^<>=~!@&|";
const SINGLE: &[u8] = b"(){}[],:?$#";

fn quoted(bytes: &[u8], prefix: usize) -> Option<usize> {
    let quote = bytes[prefix];
    let escape = prefix == 1 && bytes[0].eq_ignore_ascii_case(&b'e');
    let mut i = prefix + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if bytes.get(i + 1) != Some(&quote) {
                return Some(i + 1);
            }
            i += 1;
        } else if escape && bytes[i] == b'\\' {
            i += 1;
        }
        i += 1;
    }
    None
}

fn block_comment(bytes: &[u8]) -> Option<usize> {
    let mut depth = 1;
    let mut i = 2;
    while i + 1 < bytes.len() {
        match &bytes[i..i + 2] {
            b"/*" => depth += 1,
            b"*/" => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 2);
                }
            }
            _ => {
                i += 1;
                continue;
            }
        }
        i += 2;
    }
    None
}

fn dollar_marker(bytes: &[u8]) -> Option<usize> {
    if bytes.get(1)?.is_ascii_digit() {
        return None;
    }
    for (i, &c) in bytes.iter().enumerate().skip(1) {
        if c == b'$' {
            return Some(i + 1);
        }
        if c.is_ascii() && !c.is_ascii_alphanumeric() && c != b'_' {
            break;
        }
    }
    None
}

fn number(b: &[u8]) -> usize {
    let mut i = 1;
    while i < b.len() {
        match b[i] {
            b'0'..=b'9' | b'.' => {}
            b'_' if b[i - 1].is_ascii_digit() && b.get(i + 1).is_some_and(u8::is_ascii_digit) => {}
            b'e' | b'E'
                if !matches!(b[i - 1], b'e' | b'E')
                    && (b[0].is_ascii_digit() || b[i - 1].is_ascii_digit()) => {}
            b'+' | b'-' if matches!(b[i - 1], b'e' | b'E') => {}
            _ => {
                while !b[i - 1].is_ascii_digit() && b[i - 1] != b'.' {
                    i -= 1;
                }
                break;
            }
        }
        i += 1;
    }
    i
}

pub(super) fn scan<'a>(
    sql: &'a str,
    mut emit: impl FnMut(usize, &'static str, &'a str, bool) -> Result<()>,
) -> Result<bool> {
    let mut pos = 0;
    let mut unfinished = false;
    while pos < sql.len() {
        let rest = &sql[pos..];
        let b = rest.as_bytes();
        let mut signs = 0;
        let (len, label) = match b[0] {
            c if c.is_ascii_whitespace() => {
                pos += 1;
                continue;
            }
            b';' => (1, "TERMINATOR"),
            b'-' if rest.starts_with("--") => (
                rest.find(['\r', '\n']).map_or(b.len(), |i| i + 1),
                "COMMENT",
            ),
            b'/' if rest.starts_with("/*") => {
                let end = block_comment(b);
                unfinished = end.is_none();
                (end.unwrap_or(b.len()), "COMMENT")
            }
            b'$' if b.len() == 1 => (1, "IDENTIFIER"),
            b'$' => {
                if let Some(n) = dollar_marker(b) {
                    let end = rest[n..].find(&rest[..n]).map(|i| i + 2 * n);
                    unfinished = end.is_none();
                    (end.unwrap_or(b.len()), "STRING_LITERAL")
                } else {
                    (1, "OPERATOR")
                }
            }
            c if b"'\"`".contains(&c) || (b"eEnNxXbB".contains(&c) && b.get(1) == Some(&b'\'')) => {
                let prefix = usize::from(c.is_ascii_alphabetic());
                let end = quoted(b, prefix);
                unfinished = end.is_none();
                (
                    end.unwrap_or(b.len()),
                    if b[prefix] == b'\'' {
                        "STRING_LITERAL"
                    } else {
                        "IDENTIFIER"
                    },
                )
            }
            b'.' if !b.get(1).is_some_and(u8::is_ascii_digit) => (1, "OPERATOR"),
            b'0'..=b'9' | b'.' => (number(b), "NUMBER_LITERAL"),
            b':' if matches!(b.get(1), Some(b':' | b'='))
                && !b.get(2).is_some_and(|c| OPERATORS.contains(c)) =>
            {
                (2, "OPERATOR")
            }
            c if rest.starts_with(":=") || OPERATORS.contains(&c) => {
                let mut end = 1;
                while end < b.len()
                    && OPERATORS.contains(&b[end])
                    && !b[end..].starts_with(b"--")
                    && !b[end..].starts_with(b"/*")
                {
                    end += 1;
                }
                // PostgreSQL trims trailing signs unless the run has a special operator.
                if !b[..end].iter().any(|c| b"~!@%^&|".contains(c)) {
                    while end > 1 && matches!(b[end - 1], b'+' | b'-') {
                        end -= 1;
                        signs += 1;
                    }
                }
                (end, "OPERATOR")
            }
            c if SINGLE.contains(&c) => (1, "OPERATOR"),
            _ => {
                let n = b
                    .iter()
                    .position(|&c| {
                        c.is_ascii_whitespace()
                            || OPERATORS.contains(&c)
                            || (c != b'$' && SINGLE.contains(&c))
                            || b"';`\".".contains(&c)
                    })
                    .unwrap_or(b.len());
                (n, "IDENTIFIER")
            }
        };
        emit(pos, label, &rest[..len], unfinished)?;
        pos += len;
        for _ in 0..signs {
            emit(pos, "OPERATOR", &sql[pos..pos + 1], false)?;
            pos += 1;
        }
    }
    Ok(unfinished)
}

// sqlparser restricts tags to alphanumerics and underscores and stops at
// the first */ even in a nested comment. It also consumes past a bare CR
// in line comments. Keep those spans opaque to it.
pub(crate) fn execution_tokens(sql: &str) -> Result<Vec<Token>> {
    use sqlparser::{ast::DollarQuotedString, dialect::DuckDbDialect, tokenizer::Tokenizer};

    let ordinary = |part: &str| {
        Tokenizer::new(&DuckDbDialect {}, part)
            .tokenize()
            .map_err(|e| e.to_string())
    };
    let mut tokens = Vec::new();
    let mut start = 0;
    if sql.contains('`')
        || (sql.contains('\r') && sql.contains("--"))
        || (sql.contains('$') && !sql.is_ascii())
        || sql.matches("/*").nth(1).is_some()
    {
        scan(sql, |pos, label, word, unfinished| {
            if label == "IDENTIFIER" && word.starts_with('`') {
                if unfinished {
                    return Err("unterminated quoted identifier".into());
                }
                tokens.extend(ordinary(&sql[start..pos])?);
                tokens.push(Token::make_word(
                    &word[1..word.len() - 1].replace("``", "`"),
                    Some('`'),
                ));
            } else if label == "STRING_LITERAL" && word.starts_with('$') {
                let n = dollar_marker(word.as_bytes()).unwrap();
                let tag = &word[1..n - 1];
                if tag.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    return Ok(());
                }
                if unfinished {
                    return Err("unterminated dollar-quoted string".into());
                }
                tokens.extend(ordinary(&sql[start..pos])?);
                tokens.push(Token::DollarQuotedString(DollarQuotedString {
                    tag: Some(tag.into()),
                    value: word[n..word.len() - n].into(),
                }));
            } else if label == "COMMENT"
                && ((word.starts_with("/*") && word[2..].contains("/*"))
                    || (word.starts_with("--") && word.ends_with('\r')))
            {
                if unfinished {
                    return Err("unterminated block comment".into());
                }
                tokens.extend(ordinary(&sql[start..pos])?);
            } else {
                return Ok(());
            }
            start = pos + word.len();
            Ok(())
        })?;
    }
    if start == 0 {
        tokens = ordinary(sql)?;
    } else {
        tokens.extend(ordinary(&sql[start..])?);
    }
    tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
    Ok(tokens)
}

fn highlight(sql: &str) -> Result<Vec<crate::Row>> {
    let mut starts = Vec::new();
    let mut labels = Vec::new();
    let mut words = Vec::new();
    let unfinished = scan(sql, |pos, label, word, _| {
        if words.len() >= super::super::MAX_PRODUCT_ROWS {
            return Err("token limit".into());
        }
        starts.push(pos);
        labels.push(if label == "IDENTIFIER" && grammar::keyword(word) {
            "KEYWORD"
        } else {
            label
        });
        words.push(word);
        Ok(())
    })?;
    let complete = words.len() - usize::from(unfinished);
    grammar::annotate(&words[..complete], &mut labels[..complete]);
    Ok(starts
        .into_iter()
        .zip(labels)
        .zip(words)
        .map(|((start, label), word)| {
            vec![
                Value::Int(start as i32),
                Value::Text(label.into()),
                Value::Text(word.into()),
            ]
        })
        .collect())
}

impl Catalog {
    pub(in crate::query) fn sql_tokenize(&self, mut arg: Expr) -> Result<Table> {
        arg.bind(&[], &[])?;
        let rows = if self.schema_only {
            vec![]
        } else {
            match arg.eval(&[])? {
                Value::Text(sql) => highlight(&sql)?,
                Value::Null => {
                    return Err("sql_auto_complete first parameter cannot be NULL".into());
                }
                _ => return Err("sql_tokenize requires VARCHAR".into()),
            }
        };
        Ok(Table {
            types: vec![Type::Int, Type::Text, Type::Text],
            data: Output {
                names: ["start", "token_type", "word"].map(String::from).to_vec(),
                rows,
            },
        })
    }
}

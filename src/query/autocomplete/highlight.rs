//! Source-preserving highlighting, adapted from DuckDB's PEG base_tokenizer.cpp
//! and highlight_tokenizer.cpp (see LICENSE.duckdb). Unlike completion, keep
//! comments, statement boundaries and unfinished tokens.
use super::{Catalog, Expr, Output, Result, Table, Token, Type, Value, grammar};

const OPERATORS: &[u8] = b"+-*/%^<>=~!@&|";
const PEG_OPERATORS: &[u8] = b"+-*/%^<>=~!@&|\\";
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

fn scan<'a>(
    sql: &'a str,
    operators: &[u8],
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
                && !b.get(2).is_some_and(|c| operators.contains(c)) =>
            {
                (2, "OPERATOR")
            }
            c if rest.starts_with(":=") || operators.contains(&c) => {
                let mut end = 1;
                while end < b.len()
                    && operators.contains(&b[end])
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
                            || operators.contains(&c)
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

// sqlparser can consume the start of a block comment as integer division
// (8//**/2), stop at a nested closing delimiter, or read past a bare CR.
// Keep these comments and unsupported dollar tags opaque to it.
pub(crate) fn execution_tokens(sql: &str) -> Result<Vec<Token>> {
    use crate::numeric::tokenize;
    use sqlparser::ast::DollarQuotedString;

    let mut tokens = Vec::new();
    let mut start = 0;
    if (sql.contains('\r') && sql.contains("--"))
        || (sql.contains('$') && !sql.is_ascii())
        || sql.contains("/*")
    {
        scan(sql, OPERATORS, |pos, label, word, unfinished| {
            if label == "STRING_LITERAL" && word.starts_with('$') {
                let n = dollar_marker(word.as_bytes()).unwrap();
                let tag = &word[1..n - 1];
                if tag.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    return Ok(());
                }
                if unfinished {
                    return Err("unterminated dollar-quoted string".into());
                }
                tokens.extend(tokenize(&sql[start..pos])?);
                tokens.push(Token::DollarQuotedString(DollarQuotedString {
                    tag: Some(tag.into()),
                    value: word[n..word.len() - n].into(),
                }));
            } else if label == "COMMENT" && (word.starts_with("/*") || word.ends_with('\r')) {
                if unfinished {
                    return Err("unterminated block comment".into());
                }
                tokens.extend(tokenize(&sql[start..pos])?);
            } else {
                return Ok(());
            }
            start = pos + word.len();
            Ok(())
        })?;
    }
    if start == 0 {
        tokens = tokenize(sql)?;
    } else {
        tokens.extend(tokenize(&sql[start..])?);
    }
    tokens.retain(|t| !matches!(t, Token::Whitespace(_)));
    Ok(tokens)
}

fn highlight(sql: &str) -> Result<Vec<crate::Row>> {
    let mut starts = Vec::new();
    let mut labels = Vec::new();
    let mut words = Vec::new();
    let unfinished = scan(sql, OPERATORS, |pos, label, word, _| {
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
        // DuckDB evaluates table-function arguments at bind time, even for skipped CTAS.
        let rows = match arg.eval(&[])? {
            Value::Text(_) if self.schema_only => vec![],
            Value::Text(sql) => highlight(&sql)?,
            Value::Null => {
                return Err("sql_auto_complete first parameter cannot be NULL".into());
            }
            _ => return Err("sql_tokenize requires VARCHAR".into()),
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

// Parser::StripUnicodeSpaces runs before tokenization. It skips quoted
// regions and line comments, but does not recognize block comments.
fn parser_sql(sql: &str) -> std::borrow::Cow<'_, str> {
    if sql.is_ascii() {
        return sql.into();
    }
    let mut rest = sql;
    let mut result = String::new();
    let mut copied = 0;
    while rest.len() >= 3 {
        let bytes = rest.as_bytes();
        let width = match bytes[0] {
            b'\'' | b'"' => quoted(bytes, 0).unwrap_or(rest.len()),
            b'-' if rest.starts_with("--") => rest.find(['\r', '\n']).unwrap_or(rest.len()),
            b'$' if !bytes[1].is_ascii_digit() => {
                // StripUnicodeSpaces searches from the opening tag's final
                // dollar and resumes at the closing tag's final dollar.
                let end = bytes[1..]
                    .iter()
                    .position(|c| c.is_ascii() && !c.is_ascii_alphanumeric() && *c != b'_')
                    .map_or(rest.len(), |i| i + 1);
                if bytes.get(end) == Some(&b'$') {
                    rest[end..]
                        .find(&rest[..=end])
                        .map_or(rest.len(), |i| i + 2 * end)
                } else {
                    end
                }
            }
            _ => {
                let c = rest.chars().next().unwrap();
                if matches!(
                    c,
                    '\u{a0}' | '\u{2000}'
                        ..='\u{200b}'
                            | '\u{202f}'
                            | '\u{205f}'
                            | '\u{2060}'
                            | '\u{3000}'
                            | '\u{feff}'
                ) {
                    let pos = sql.len() - rest.len();
                    result.push_str(&sql[copied..pos]);
                    result.push_str(&"   "[..c.len_utf8()]);
                    copied = pos + c.len_utf8();
                }
                c.len_utf8()
            }
        };
        rest = &rest[width..];
    }
    if copied == 0 {
        return sql.into();
    }
    result.push_str(&sql[copied..]);
    result.into()
}

// CheckPEGParserBind at 0a7e8df597 returns when TokenizeInput is false.
// Only autocomplete emits END_OF_INPUT_AUTOCOMPLETE, so the parser behavior
// reports lexical errors but never reaches the Program matcher.
fn check_peg_input(sql: &str) -> Result<()> {
    scan(
        &parser_sql(sql),
        PEG_OPERATORS,
        |_, label, word, unfinished| {
            if unfinished {
                match label {
                    "COMMENT" => {
                        return Err(format!("unterminated /* comment at or near \"{word}\""));
                    }
                    "IDENTIFIER" => return Err("unterminated quoted identifier".into()),
                    // Dollar strings use PushToken, not the throwing OnLastToken.
                    "STRING_LITERAL" if !word.starts_with('$') => {
                        return Err("unterminated string literal".into());
                    }
                    _ => {}
                }
            }
            Ok(())
        },
    )?;
    Ok(())
}

impl Catalog {
    pub(in crate::query) fn check_peg_parser(mut arg: Expr) -> Result<Table> {
        arg.bind(&[], &[])?;
        // DuckDB checks the input at bind time, even for skipped CTAS.
        match arg.eval(&[])? {
            Value::Text(sql) => check_peg_input(&sql)?,
            Value::Null => return Err("sql_auto_complete first parameter cannot be NULL".into()),
            _ => return Err("check_peg_parser requires VARCHAR".into()),
        }
        Ok(Table {
            types: vec![Type::Bool],
            data: Output {
                names: vec!["success".into()],
                rows: vec![],
            },
        })
    }
}

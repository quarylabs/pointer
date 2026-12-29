use super::{Result, Token};
use regex::Regex;
use sqlparser::{dialect::DuckDbDialect, tokenizer::Tokenizer};
use std::sync::LazyLock;

// sqlparser splits 1_2 into a number and a possible alias. Only normalize
// at number tokens, never inside quoted text, identifiers or comments.
pub(super) fn tokenize(sql: &str) -> Result<Vec<Token>> {
    let tokens = Tokenizer::new(&DuckDbDialect {}, sql)
        .tokenize_with_location()
        .map_err(|e| e.to_string())?;
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
        let digits = "[0-9](?:_?[0-9])*";
        let exponent = format!("[eE][+-]?{digits}");
        Regex::new(&format!(
            r"^(?:{digits}(?:\.(?:{digits})?)?|\.{digits})(?:{exponent}({exponent})?)?"
        ))
        .unwrap()
    });
    let mut normalized = String::new();
    let mut copied = 0;
    let mut chars = sql.char_indices();
    let (mut line, mut column) = (1, 1);
    for pair in tokens.windows(2) {
        if !matches!(&pair[0].token, Token::Number(n, false) if !n.ends_with('.'))
            || !matches!(&pair[1].token, Token::Word(w) if w.quote_style.is_none()
                && matches!(w.value.as_bytes(), [b'_', b'0'..=b'9', ..]))
        {
            continue;
        }
        // Spans count Unicode characters; advance once across the original SQL.
        let start = pair[0].span.start;
        while (line, column) < (start.line, start.column) {
            if chars.next().unwrap().1 == '\n' {
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
        }
        let offset = chars.offset();
        if offset < copied {
            continue;
        }
        if let Some(parts) = NUMBER.captures(&sql[offset..]) {
            if parts.get(1).is_some() {
                return Err("repeated numeric exponent".into());
            }
            let number = parts.get(0).unwrap();
            normalized.push_str(&sql[copied..offset]);
            normalized.extend(number.as_str().chars().filter(|&c| c != '_'));
            copied = offset + number.end();
            // Otherwise sqlparser consumes an adjacent L as a long suffix.
            if sql[copied..].starts_with('L') {
                normalized.push(' ');
            }
        }
    }
    if copied == 0 {
        return Ok(tokens.into_iter().map(|t| t.token).collect());
    }
    normalized.push_str(&sql[copied..]);
    Tokenizer::new(&DuckDbDialect {}, &normalized)
        .tokenize()
        .map_err(|e| e.to_string())
}

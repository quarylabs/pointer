//! Native port of DuckDB 0a7e8df597 parser/peg/sql_formatter.cpp (LICENSE.duckdb).
use super::{Expr, Parser, Result, Token, Value, grammar, highlight};
use unicode_width::UnicodeWidthStr;

#[rustfmt::skip]
fn clause_line(word: &str) -> bool {
    matches!(word,
        "SELECT" | "FROM" | "WHERE" | "HAVING" | "LIMIT" | "OFFSET" | "JOIN" | "UNION"
      | "INTERSECT" | "EXCEPT" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "SET" | "RETURNING"
      | "VALUES" | "CREATE" | "DROP" | "ALTER" | "TRUNCATE" | "QUALIFY" | "PIVOT" | "UNPIVOT"
      | "REFRESH" | "INSTALL" | "LOAD" | "ATTACH" | "DETACH" | "CHECKPOINT" | "COPY" | "FORCE"
      | "GROUP BY" | "ORDER BY" | "PARTITION BY" | "UNION ALL" | "UNION DISTINCT"
      | "INTERSECT ALL" | "INTERSECT DISTINCT" | "EXCEPT ALL" | "EXCEPT DISTINCT"
      | "INNER JOIN" | "CROSS JOIN" | "NATURAL JOIN" | "LEFT JOIN" | "LEFT OUTER JOIN"
      | "RIGHT JOIN" | "RIGHT OUTER JOIN" | "FULL JOIN" | "FULL OUTER JOIN" | "INSERT INTO"
      | "DELETE FROM" | "ON CONFLICT" | "WITH RECURSIVE" | "FORCE CHECKPOINT" | "CREATE TABLE"
      | "CREATE VIEW" | "CREATE INDEX" | "CREATE UNIQUE INDEX" | "CREATE SCHEMA"
      | "CREATE SEQUENCE" | "CREATE MACRO" | "CREATE FUNCTION" | "CREATE TYPE"
      | "CREATE TEMP TABLE" | "CREATE TEMP VIEW" | "CREATE TEMPORARY TABLE"
      | "CREATE TEMPORARY VIEW" | "CREATE OR REPLACE TABLE" | "CREATE OR REPLACE VIEW"
      | "CREATE OR REPLACE INDEX" | "CREATE OR REPLACE MACRO" | "CREATE OR REPLACE FUNCTION"
      | "CREATE OR REPLACE TYPE" | "CREATE OR REPLACE TEMP TABLE"
      | "CREATE OR REPLACE TEMP VIEW" | "CREATE OR REPLACE TEMPORARY TABLE"
      | "CREATE OR REPLACE TEMPORARY VIEW" | "ALTER TABLE"
    )
}
#[rustfmt::skip]
fn structural(word: &str) -> bool {
    matches!(word,
        "SELECT" | "DISTINCT" | "FROM" | "WHERE" | "HAVING" | "LIMIT" | "OFFSET" | "GROUP"
      | "BY" | "ORDER" | "UNION" | "INTERSECT" | "EXCEPT" | "ALL" | "JOIN" | "INNER" | "LEFT"
      | "RIGHT" | "FULL" | "OUTER" | "CROSS" | "NATURAL" | "ON" | "USING" | "WITH"
      | "RECURSIVE" | "INSERT" | "INTO" | "UPDATE" | "DELETE" | "MERGE" | "MATCHED" | "SET"
      | "VALUES" | "RETURNING" | "OVERRIDING" | "CREATE" | "DROP" | "ALTER" | "TRUNCATE"
      | "TABLE" | "VIEW" | "INDEX" | "SCHEMA" | "DATABASE" | "SEQUENCE" | "MATERIALIZED"
      | "TEMP" | "TEMPORARY" | "IF" | "NOT" | "EXISTS" | "OR" | "REPLACE" | "UNIQUE"
      | "PRIMARY" | "KEY" | "FOREIGN" | "REFERENCES" | "DEFAULT" | "CONSTRAINT" | "CHECK"
      | "GENERATED" | "ALWAYS" | "IDENTITY" | "STORED" | "VIRTUAL" | "COLUMN" | "ADD"
      | "RENAME" | "COPY" | "AND" | "IS" | "NULL" | "TRUE" | "FALSE" | "IN" | "LIKE" | "ILIKE"
      | "GLOB" | "BETWEEN" | "SIMILAR" | "SOME" | "ANY" | "OVERLAPS" | "CASE" | "WHEN" | "THEN"
      | "ELSE" | "END" | "AS" | "ASC" | "DESC" | "NULLS" | "FIRST" | "LAST" | "OVER"
      | "PARTITION" | "ROWS" | "RANGE" | "GROUPS" | "UNBOUNDED" | "PRECEDING" | "FOLLOWING"
      | "CURRENT" | "ROW" | "EXCLUDE" | "TIES" | "OTHERS" | "CAST" | "TRY_CAST" | "QUALIFY"
      | "PIVOT" | "UNPIVOT" | "BEGIN" | "COMMIT" | "ROLLBACK" | "TRANSACTION" | "SAVEPOINT"
      | "RELEASE" | "EXPLAIN" | "ANALYZE" | "DESCRIBE" | "SHOW" | "PRAGMA" | "ATTACH"
      | "DETACH" | "CHECKPOINT" | "VACUUM" | "LOAD" | "INSTALL" | "FORCE" | "POSITIONAL"
      | "ASOF" | "LATERAL" | "TABLESAMPLE" | "REPEATABLE" | "SYSTEM" | "BERNOULLI"
      | "RESERVOIR" | "NEAREST" | "APPROX" | "EXACT" | "DISTANCE" | "SIMILARITY"
    )
}
#[rustfmt::skip]
fn tight_call(word: &str) -> bool {
    matches!(word,
        "COALESCE" | "NULLIF" | "CAST" | "TRY_CAST" | "EXTRACT" | "OVERLAY" | "POSITION"
      | "SUBSTRING" | "TRIM" | "GROUPING" | "GROUPING_ID" | "TREAT" | "XMLATTRIBUTES"
      | "XMLCONCAT" | "XMLELEMENT" | "XMLFOREST" | "XMLNAMESPACES" | "XMLPARSE" | "XMLPI"
      | "XMLROOT" | "XMLSERIALIZE" | "XMLTABLE" | "XMLEXISTS" | "BIGINT" | "BIT" | "BOOLEAN"
      | "CHAR" | "CHARACTER" | "DEC" | "DECIMAL" | "FLOAT" | "INT" | "INTEGER" | "INTERVAL"
      | "MAP" | "NATIONAL" | "NCHAR" | "NUMERIC" | "PRECISION" | "REAL" | "SMALLINT" | "STRUCT"
      | "TIME" | "TIMESTAMP" | "VARCHAR"
    )
}

#[derive(Clone)]
pub(crate) struct FormatConfig {
    indent: usize,
    width: usize,
    case: String,
    options: Vec<(String, String)>,
    null: bool,
}

fn size(s: &str) -> Result<usize> {
    let s = s.trim_start();
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let n = digits[..end].parse::<usize>().map_err(|_| "stoull")?;
    Ok(if s.starts_with('-') {
        n.wrapping_neg()
    } else {
        n
    })
}

impl Parser {
    pub(crate) fn format_sql_expr(&mut self, depth: u8) -> Result<Expr> {
        if self.at_keyword(0, "sql")
            && matches!(
                self.tokens.as_slice().get(1),
                Some(Token::Assignment | Token::RArrow)
            )
        {
            self.tokens.nth(1);
        }
        let input = self.expr(0, depth)?;
        let mut config = FormatConfig {
            indent: 4,
            width: 100,
            case: "upper".into(),
            options: vec![],
            null: false,
        };
        if self.eat(Token::Comma) {
            if self.keyword("config") && !self.eat(Token::Assignment) {
                self.expect(Token::RArrow)?;
            }
            if self.keyword("null") {
                config.null = true;
            } else {
                self.require("map")?;
                self.expect(Token::LBrace)?;
                while !self.eat(Token::RBrace) {
                    let Some(Token::SingleQuotedString(key)) = self.tokens.next() else {
                        return Err("expected constant formatter key".into());
                    };
                    if config.options.iter().any(|(k, _)| k == &key) {
                        return Err("Map keys must be unique.".into());
                    }
                    self.expect(Token::Colon)?;
                    let value = match self.tokens.next() {
                        Some(Token::SingleQuotedString(v) | Token::Number(v, _)) => v,
                        Some(Token::DollarQuotedString(s)) => s.value,
                        _ => return Err("expected constant formatter value".into()),
                    };
                    match key.to_ascii_lowercase().as_str() {
                        "indent_size" => config.indent = size(&value)?,
                        "inline_threshold" => config.width = size(&value)?,
                        "keyword_case" => {
                            config.case = value.to_ascii_lowercase();
                            if !matches!(config.case.as_str(), "upper" | "lower" | "preserve") {
                                return Err(format!(
                                    "duckdb_format_sql: keyword_case must be 'upper', 'lower', or 'preserve'; got '{value}'"
                                ));
                            }
                        }
                        key => {
                            return Err(format!("duckdb_format_sql: unknown config key '{key}'"));
                        }
                    }
                    config.options.push((key, value));
                    if !self.eat(Token::Comma) {
                        self.expect(Token::RBrace)?;
                        break;
                    }
                }
            }
        }
        self.expect(Token::RParen)?;
        Ok(Expr::FormatSql(Box::new(input), Box::new(config)))
    }
}

struct Lexeme<'a> {
    pos: usize,
    text: &'a str,
    kind: &'static str,
}

fn scan(sql: &str) -> Result<Vec<Lexeme<'_>>> {
    let mut tokens = vec![];
    highlight::scan(sql, |pos, kind, text, _| {
        if tokens.len() >= super::super::MAX_PRODUCT_ROWS {
            return Err("token limit".into());
        }
        tokens.push(Lexeme { pos, text, kind });
        Ok(())
    })?;
    Ok(tokens)
}

fn parameter(tokens: &[Lexeme]) -> bool {
    tokens[0].text == "$"
        && tokens
            .get(1)
            .is_some_and(|t| matches!(t.kind, "IDENTIFIER" | "NUMBER_LITERAL"))
}

fn compound(tokens: &[Lexeme]) -> Option<(usize, String)> {
    let mut words = String::new();
    let mut best = None;
    for (i, t) in tokens.iter().take(5).enumerate() {
        if t.kind != "IDENTIFIER" || !grammar::keyword(t.text) {
            break;
        }
        if i > 0 {
            words.push(' ')
        }
        words.push_str(&t.text.to_ascii_uppercase());
        let create = words.rsplit_once(' ').is_some_and(|(prefix, object)| {
            matches!(
                prefix,
                "CREATE"
                    | "CREATE TEMP"
                    | "CREATE TEMPORARY"
                    | "CREATE OR REPLACE"
                    | "CREATE OR REPLACE TEMP"
                    | "CREATE OR REPLACE TEMPORARY"
            ) && matches!(
                object,
                "TABLE" | "VIEW" | "INDEX" | "SCHEMA" | "SEQUENCE" | "MACRO" | "FUNCTION" | "TYPE"
            )
        });
        if clause_line(&words)
            || create
            || matches!(
                words.as_str(),
                "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL"
            )
        {
            best = Some((i + 1, words.clone()))
        }
    }
    best
}

fn space(line: &mut String) {
    if !line.is_empty() && !line.ends_with([' ', '(', '.', '[', ':']) {
        line.push(' ')
    }
}

// Keep logical lines separate: newlines inside quoted tokens are data.
#[derive(Default)]
struct Layout {
    lines: Vec<String>,
    line: String,
    bytes: usize,
}
const MAX_BYTES: usize = 16 * 1024 * 1024;
impl Layout {
    fn pad(&mut self, indent: usize) -> Result<()> {
        if self.bytes + indent > MAX_BYTES {
            return Err("SQL formatter output limit".into());
        }
        self.line.extend(std::iter::repeat_n(' ', indent));
        Ok(())
    }
    fn newline(&mut self, indent: usize) -> Result<()> {
        self.bytes += self.line.len() + 1;
        self.lines.push(std::mem::take(&mut self.line));
        self.pad(indent)
    }
}

impl FormatConfig {
    pub(crate) fn default_sql(&self, x: &Expr) -> Result<String> {
        let args = if self.null {
            ", NULL".into()
        } else if self.options.is_empty() {
            String::new()
        } else {
            let entries = self
                .options
                .iter()
                .map(|(k, v)| format!("'{k}': '{}'", v.replace('\'', "''")))
                .collect::<Vec<_>>();
            format!(", MAP {{{}}}", entries.join(", "))
        };
        Ok(format!("duckdb_format_sql({}{args})", x.default_sql()?))
    }
    fn spelling(&self, upper: &str, orig: &str, clause: bool) -> String {
        match self.case.as_str() {
            "lower" => upper.to_ascii_lowercase(),
            "upper" if clause || structural(upper) => upper.to_string(),
            _ => orig.to_string(),
        }
    }
    pub(crate) fn format(&self, sql: &str) -> Result<Value> {
        if self.null {
            return Ok(Value::Null);
        }
        if self.indent > 65_536 || sql.len() > MAX_BYTES {
            return Err("SQL formatter size limit".into());
        }
        let tokens = scan(sql)?;
        if tokens.is_empty() {
            return Ok(Value::Text(sql.into()));
        }
        let mut lines = self.multiline(sql, &tokens)?;
        drop(tokens);
        if self.width > 0 {
            lines = self.merge(lines, true);
            lines = self.merge(lines, false);
            self.collapse(&mut lines);
        }
        lines = self.tables(lines)?;
        if self.width > 0 {
            lines = self.expand(lines, true)?;
            lines = self.expand(lines, false)?;
        }
        Ok(Value::Text(
            lines.join("\n").trim_end_matches([' ', '\n', '\r']).into(),
        ))
    }
    fn multiline(&self, sql: &str, tokens: &[Lexeme]) -> Result<Vec<String>> {
        let mut out = Layout::default();
        let mut stack: Vec<bool> = vec![];
        let mut prev = String::new();
        let mut last = String::new();
        let mut after = false;
        let mut between = false;
        let mut i = 0;
        while i < tokens.len() {
            let indent = 2 * stack.len() * self.indent;
            let content = indent + self.indent;
            let t = &tokens[i];
            let word = t.text;
            let mut next = i + 1;
            let mut next_kw = String::new();
            let mut next_after = false;
            match word {
                ";" => {
                    between = false;
                    last.clear();
                    out.line.push(';');
                    if let Some(follow) = tokens.get(next) {
                        out.newline(0)?;
                        if sql[t.pos + 1..follow.pos].matches('\n').nth(1).is_some() {
                            out.newline(0)?
                        }
                    }
                }
                _ if t.kind == "COMMENT" => {
                    if word.starts_with("/*") && out.line.is_empty() && !out.lines.is_empty() {
                        out.pad(indent)?
                    } else {
                        space(&mut out.line)
                    }
                    out.line.push_str(word.trim_end_matches(['\r', '\n']));
                    out.newline(0)?;
                }
                "(" | "[" | "{" => {
                    if word == "{" && after {
                        out.newline(content)?
                    } else if word == "[" && out.line.ends_with(':') {
                        out.line.push(' ')
                    } else if word != "(" || (!prev.is_empty() && !tight_call(&prev)) {
                        space(&mut out.line)
                    }
                    out.line.push_str(word);
                    stack.push(word == "{");
                    next_after = word == "{";
                }
                ")" | "]" | "}" => {
                    let clauses = stack.pop().unwrap_or_default();
                    if word == "]" {
                        if out.line.ends_with(' ') {
                            out.line.pop();
                        }
                    } else if (clauses || word == "}") && !out.line.is_empty() {
                        out.newline(indent.saturating_sub(self.indent))?
                    }
                    out.line.push_str(word);
                }
                "," => {
                    out.line.push(',');
                    if stack.last() == Some(&false) {
                        out.line.push(' ')
                    } else {
                        out.newline(content)?
                    }
                }
                "." | ":" | "::" => {
                    if out.line.ends_with(' ') {
                        out.line.pop();
                    }
                    out.line.push_str(word);
                    if word == ":" {
                        out.line.push(' ')
                    }
                }
                _ if parameter(&tokens[i..]) => {
                    if after {
                        out.newline(content)?
                    } else {
                        space(&mut out.line)
                    }
                    out.line.push('$');
                    out.line.push_str(tokens[next].text);
                    next += 1;
                }
                _ if t.kind == "IDENTIFIER" && grammar::keyword(word) => {
                    if let Some((n, upper)) = compound(&tokens[i..])
                        && !(upper == "FROM" && last == "COPY")
                    {
                        if !out.line.is_empty() {
                            out.newline(indent)?
                        } else if indent > 0 {
                            out.pad(indent)?
                        }
                        let original = tokens[i..i + n]
                            .iter()
                            .map(|t| t.text)
                            .collect::<Vec<_>>()
                            .join(" ");
                        out.line.push_str(&self.spelling(&upper, &original, true));
                        next_kw = upper.split_whitespace().next_back().unwrap().into();
                        next_after = !matches!(upper.as_str(), "WITH" | "WITH RECURSIVE");
                        last = upper;
                        if let Some(top) = stack.last_mut() {
                            *top = true
                        }
                        next = i + n;
                    } else {
                        next_kw = word.to_ascii_uppercase();
                        if next_kw == "BETWEEN" {
                            between = true
                        }
                        if matches!(next_kw.as_str(), "AND" | "OR") {
                            let flat =
                                (next_kw == "AND" && between) || stack.last() == Some(&false);
                            if next_kw == "AND" {
                                between = false
                            }
                            if flat {
                                space(&mut out.line);
                                next_after = after
                            } else if !out.line.is_empty() {
                                out.newline(content)?
                            } else {
                                out.pad(content)?
                            }
                        } else if after {
                            out.newline(content)?
                        } else {
                            space(&mut out.line)
                        }
                        out.line.push_str(&self.spelling(&next_kw, word, false));
                    }
                }
                _ => {
                    if after {
                        out.newline(content)?
                    } else {
                        space(&mut out.line)
                    }
                    out.line.push_str(word)
                }
            }
            after = next_after;
            prev = next_kw;
            i = next;
        }
        out.newline(0)?;
        Ok(out.lines)
    }
    fn merge(&self, lines: Vec<String>, braces: bool) -> Vec<String> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let line = &lines[i];
            let upper = line.trim_start_matches(' ').to_ascii_uppercase();
            let ind = indent(line);
            let start = i + 1;
            let mut end = start;
            let mut simple = true;
            if braces && line.ends_with('{') {
                while end < lines.len() && lines[end].trim_start_matches(' ') != "}" {
                    end += 1
                }
                simple = end < lines.len();
            } else if !braces && clause_line(&upper) {
                for s in &lines[start..] {
                    if indent(s) <= ind || indent(s) == s.len() {
                        break;
                    }
                    if indent(s) > ind + self.indent
                        || clause_line(&s.trim_start_matches(' ').to_ascii_uppercase())
                    {
                        simple = false;
                        break;
                    }
                    end += 1;
                    if s.contains('\n') {
                        break;
                    }
                }
                if end > start && lines[start..end - 1].iter().any(|s| s.contains("--")) {
                    simple = false
                }
            }
            if simple && end > start {
                let mut merged = line.clone();
                for s in &lines[start..end] {
                    merged.push(' ');
                    merged.push_str(s.trim_start_matches(' '))
                }
                if braces {
                    merged.push_str(" }")
                }
                if (!braces && end == start + 1) || merged.width() <= self.width {
                    out.push(merged);
                    i = end + usize::from(braces);
                    continue;
                }
            }
            if !braces
                && clause_line(&upper)
                && (upper.starts_with("CREATE") || upper == "COPY")
                && let Some(s) = lines.get(start)
                && indent(s) > ind
            {
                out.push(format!("{line} {}", s.trim_start_matches(' ')));
                i += 2;
                continue;
            }
            out.push(line.clone());
            i += 1;
        }
        out
    }

    fn collapse(&self, lines: &mut Vec<String>) {
        let mut i = 0;
        let mut removed = Vec::new();
        while i < lines.len() {
            let ind = indent(&lines[i]);
            if !matches!(
                lines[i][ind..].to_ascii_uppercase().as_str(),
                "WHERE" | "HAVING"
            ) {
                i += 1;
                continue;
            }
            let mut end = i + 1;
            while end < lines.len()
                && indent(&lines[end]) > ind
                && indent(&lines[end]) < lines[end].len()
            {
                end += 1
            }
            if end > i + 1
                && lines[i + 1..end]
                    .iter()
                    .all(|s| indent(s) <= ind + self.indent)
            {
                let merged = format!("{} {}", lines[i], lines[i + 1].trim_start_matches(' '));
                if merged.width() <= self.width {
                    lines[i] = merged;
                    for s in &mut lines[i + 2..end] {
                        let text = s.trim_start_matches(' ');
                        let upper = text.to_ascii_uppercase();
                        if upper.starts_with("AND ") || upper.starts_with("OR ") {
                            *s = format!("{}{text}", " ".repeat(ind + 2))
                        }
                    }
                    removed.push(i + 1);
                }
            }
            i = end;
        }
        let mut removed = removed.into_iter().peekable();
        let mut index = 0;
        lines.retain(|_| {
            let keep = removed.next_if_eq(&index).is_none();
            index += 1;
            keep
        });
    }

    fn tables(&self, lines: Vec<String>) -> Result<Vec<String>> {
        let mut out = vec![];
        let mut bytes = 0;
        let mut iter = lines.into_iter().peekable();
        while let Some(mut line) = iter.next() {
            let upper = line.trim_start_matches(' ').to_ascii_uppercase();
            if [
                "CREATE TABLE",
                "CREATE TEMP TABLE",
                "CREATE TEMPORARY TABLE",
                "CREATE OR REPLACE TABLE",
                "CREATE OR REPLACE TEMP TABLE",
                "CREATE OR REPLACE TEMPORARY TABLE",
            ]
            .iter()
            .any(|prefix| {
                upper
                    .strip_prefix(prefix)
                    .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with([' ', '(']))
            }) && !upper.split_whitespace().any(|w| w == "AS")
            {
                // As in the pin, locate the column list on its original line,
                // before joining the CREATE prefix (which can contain a comment).
                let mut offset = 0;
                if !code(&line)?.iter().any(|t| t.text == "(")
                    && let Some(next) = iter.peek()
                    && paren_list(next, true)?.is_some()
                {
                    line.push(' ');
                    offset = line.len();
                    line.push_str(iter.next().unwrap().trim_start_matches(' '));
                }
                if let Some(mut list) = paren_list(&line[offset..], true)?
                    && list.parts.len() > 1
                {
                    list.open += offset;
                    list.close += offset;
                    let before = out.len();
                    self.write_list(&line, list, true, &mut out)?;
                    bytes += out[before..].iter().map(|s| s.len() + 1).sum::<usize>();
                    if bytes > MAX_BYTES {
                        return Err("SQL formatter output limit".into());
                    }
                    continue;
                }
            }
            bytes += line.len() + 1;
            if bytes > MAX_BYTES {
                return Err("SQL formatter output limit".into());
            }
            out.push(line);
        }
        Ok(out)
    }

    fn write_list(
        &self,
        line: &str,
        list: ParenList,
        table: bool,
        out: &mut Vec<String>,
    ) -> Result<()> {
        let ind = indent(line);
        let last = list.parts.len() - 1;
        check_padding(ind + self.indent, last + 1)?;
        out.push(line[..=list.open].into());
        for (i, part) in list.parts.into_iter().enumerate() {
            let suffix = if i < last {
                ","
            } else if table {
                ""
            } else {
                &line[list.close..]
            };
            out.push(format!("{}{part}{suffix}", " ".repeat(ind + self.indent)));
        }
        if table {
            out.push(format!("{}{}", " ".repeat(ind), &line[list.close..]))
        }
        Ok(())
    }

    fn expand(&self, mut lines: Vec<String>, cases: bool) -> Result<Vec<String>> {
        for _ in 0..128 {
            let mut out = vec![];
            let mut changed = false;
            let mut bytes = 0;
            for line in lines {
                let before = out.len();
                if line.width() > self.width {
                    if cases {
                        self.write_case(&line, &mut out)?
                    } else if let Some(list) = paren_list(&line, false)? {
                        self.write_list(&line, list, false, &mut out)?
                    }
                }
                if out.len() == before {
                    out.push(line)
                } else {
                    changed = true
                }
                bytes += out[before..].iter().map(|s| s.len() + 1).sum::<usize>();
                if bytes > MAX_BYTES {
                    return Err("SQL formatter output limit".into());
                }
            }
            if !changed {
                return Ok(out);
            }
            lines = out;
        }
        Err("SQL formatter nesting limit".into())
    }

    fn write_case(&self, line: &str, out: &mut Vec<String>) -> Result<()> {
        let mut depth = 0;
        let mut parens = 0;
        let mut start = 0;
        let mut part = 0;
        let mut parts = vec![];
        for t in code(line)? {
            let pos = t.pos;
            match t.text.to_ascii_uppercase().as_str() {
                "CASE" => {
                    if depth == 0 {
                        start = pos;
                        part = pos + 4
                    }
                    depth += 1
                }
                "END" if depth > 0 => {
                    depth -= 1;
                    if depth != 0 {
                        continue;
                    }
                    push_part(&mut parts, &line[part..pos]);
                    if parts.len() < 2 {
                        break;
                    }
                    let prefix = line[..start].trim_end_matches(' ');
                    let ind = if prefix.ends_with('(') {
                        indent(line) + self.indent
                    } else {
                        start
                    };
                    check_padding(ind + self.indent, parts.len() + 2)?;
                    if prefix.ends_with('(') {
                        out.push(prefix.into());
                        out.push(format!("{}CASE", " ".repeat(ind)))
                    } else {
                        out.push(line[..start + 4].into())
                    }
                    for p in parts {
                        out.push(format!("{}{p}", " ".repeat(ind + self.indent)))
                    }
                    out.push(format!("{}{}", " ".repeat(ind), &line[pos..]));
                    break;
                }
                "(" if depth > 0 => parens += 1,
                ")" if depth > 0 => parens -= 1,
                "WHEN" | "ELSE" if depth == 1 && parens == 0 => {
                    push_part(&mut parts, &line[part..pos]);
                    part = pos
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn check_padding(indent: usize, count: usize) -> Result<()> {
    if indent.saturating_mul(count) > MAX_BYTES {
        return Err("SQL formatter output limit".into());
    }
    Ok(())
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

// Later passes must never see punctuation or CASE keywords inside data.
fn code(line: &str) -> Result<Vec<Lexeme<'_>>> {
    let mut tokens = scan(line)?;
    let mut skip = false;
    tokens.retain(|t| {
        if std::mem::take(&mut skip) && matches!(t.kind, "IDENTIFIER" | "NUMBER_LITERAL") {
            return false;
        }
        skip = t.text == "$";
        !matches!(t.kind, "STRING_LITERAL" | "COMMENT") && !t.text.starts_with(['"', '`'])
    });
    Ok(tokens)
}

fn push_part<'a>(parts: &mut Vec<&'a str>, s: &'a str) {
    let s = s.trim_matches(' ');
    if !s.is_empty() {
        parts.push(s)
    }
}

struct ParenList<'a> {
    open: usize,
    close: usize,
    parts: Vec<&'a str>,
}
fn paren_list(line: &str, first: bool) -> Result<Option<ParenList<'_>>> {
    let mut best = None;
    let mut longest = 0;
    let mut depth = 0;
    let mut open = 0;
    let mut part = 0;
    let mut parts = vec![];
    for t in code(line)? {
        match t.text {
            "(" => {
                if depth == 0 {
                    open = t.pos;
                    part = open + 1;
                }
                depth += 1
            }
            ")" if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    push_part(&mut parts, &line[part..t.pos]);
                    if first || (parts.len() > 1 && t.pos - open > longest) {
                        longest = t.pos - open;
                        best = Some(ParenList {
                            open,
                            close: t.pos,
                            parts: std::mem::take(&mut parts),
                        });
                        if first {
                            break;
                        }
                    }
                    parts.clear()
                }
            }
            "," if depth == 1 => {
                push_part(&mut parts, &line[part..t.pos]);
                part = t.pos + 1
            }
            _ => {}
        }
    }
    Ok(best)
}

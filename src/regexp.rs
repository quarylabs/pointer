use super::{Expr, Parser, Result, Token, Type, Value};
use regex::{Regex, RegexBuilder};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Matches,
    Full,
    Extract,
    All,
    Replace,
    Escape,
    Split,
    SplitRegex,
}

#[derive(Default)]
struct Options {
    insensitive: bool,
    literal: bool,
    dot_nl: bool,
    global: bool,
    keep: bool,
}

pub(super) struct Call {
    kind: Kind,
    pub(super) args: Vec<Expr>,
    options: Options,
    group: Option<usize>,
    compiled: Option<Regex>,
}

impl Parser {
    pub(super) fn regexp(&mut self, depth: u8) -> Result<Option<Expr>> {
        let (kind, min, max) = if self.function("regexp_matches") {
            (Kind::Matches, 2, 3)
        } else if self.function("regexp_full_match") {
            (Kind::Full, 2, 3)
        } else if self.function("regexp_extract") {
            (Kind::Extract, 2, 4)
        } else if self.function("regexp_extract_all") {
            (Kind::All, 2, 4)
        } else if self.function("regexp_replace") {
            (Kind::Replace, 3, 4)
        } else if self.function("regexp_escape") {
            (Kind::Escape, 1, 1)
        } else if self.function("string_split")
            || self.function("str_split")
            || self.function("string_to_array")
            || self.function("split")
        {
            (Kind::Split, 2, 2)
        } else if self.function("string_split_regex")
            || self.function("str_split_regex")
            || self.function("regexp_split_to_array")
        {
            (Kind::SplitRegex, 2, 3)
        } else {
            return Ok(None);
        };
        self.regexp_args(depth, kind, min, max).map(Some)
    }

    pub(super) fn split_table(&mut self) -> Result<Expr> {
        self.regexp_args(0, Kind::SplitRegex, 2, 2)
    }

    fn regexp_args(&mut self, depth: u8, kind: Kind, min: usize, max: usize) -> Result<Expr> {
        let mut args = vec![self.expr(0, depth + 1)?];
        while args.len() < max && self.eat(Token::Comma) {
            args.push(self.expr(0, depth + 1)?);
        }
        self.expect(Token::RParen)?;
        if args.len() < min {
            return Err("missing regex argument".into());
        }
        let mut options = Options::default();
        let has_flags = (max > 2 && args.len() == max)
            || (kind == Kind::Extract
                && matches!(args.get(2), Some(Expr::Literal(Value::Text(_)))));
        if has_flags {
            let flags = args.last().unwrap();
            let Expr::Literal(Value::Text(flags)) = flags else {
                return Err("Regex options must be a constant non-NULL string".into());
            };
            for c in flags.chars() {
                match c {
                    'i' | 'c' => options.insensitive = c == 'i',
                    'l' => options.literal = true,
                    'm' | 'n' | 'p' | 's' => options.dot_nl = c == 's',
                    'g' if kind == Kind::Replace => options.global = true,
                    'k' if kind == Kind::Extract => options.keep = true,
                    'g' => {
                        return Err(
                            "Option 'g' (global replace) is only valid for regexp_replace".into(),
                        );
                    }
                    'k' => {
                        return Err(
                            "Option 'k' (keep input on no match) is only valid for regexp_extract"
                                .into(),
                        );
                    }
                    ' ' | '\t' | '\n' => (),
                    _ => return Err(format!("Unrecognized Regex option {c}").into()),
                }
            }
        }
        let group = if kind == Kind::Extract && args.len() - usize::from(has_flags) == 3 {
            let arg = &args[2];
            if !constant_group(arg) {
                return Err("Group index must be a constant integer".into());
            }
            match arg.eval(&[])? {
                Value::Null => None,
                value => match value.implicit_int() {
                    Some(n @ 0..=9) => Some(n as usize),
                    Some(_) => return Err("Group index must be between 0 and 9!".into()),
                    None => return Err("Group index must be a constant integer".into()),
                },
            }
        } else {
            Some(0)
        };
        let call = Call {
            kind,
            args,
            options,
            group,
            compiled: None,
        };
        Ok(Expr::Regex(Box::new(call)))
    }
}

fn constant_group(expr: &Expr) -> bool {
    match expr {
        Expr::Literal(_) => true,
        Expr::Cast(x, ..) | Expr::Neg(x) | Expr::Abs(x) => constant_group(x),
        Expr::Binary(l, _, r) => constant_group(l) && constant_group(r),
        _ => false,
    }
}

impl Call {
    pub(super) fn name(&self) -> &'static str {
        match self.kind {
            Kind::Matches => "regexp_matches",
            Kind::Full => "regexp_full_match",
            Kind::Extract => "regexp_extract",
            Kind::All => "regexp_extract_all",
            Kind::Replace => "regexp_replace",
            Kind::Escape => "regexp_escape",
            Kind::Split => "string_split",
            Kind::SplitRegex => "string_split_regex",
        }
    }

    pub(super) fn check_types(&self, columns: &[Type]) -> Result<()> {
        if matches!(self.kind, Kind::Split | Kind::SplitRegex)
            && self
                .args
                .iter()
                .any(|arg| !matches!(arg.ty(columns), Type::Text | Type::Null))
        {
            return Err("expected string argument to split".into());
        }
        Ok(())
    }

    pub(super) fn bind_pattern(&mut self) -> Result<()> {
        self.compiled = match self.kind {
            // Defer invalid split patterns until evaluation (e.g. skipped CASE arms).
            Kind::SplitRegex => self.literal_pattern().unwrap_or(None),
            _ => self.literal_pattern()?,
        };
        Ok(())
    }

    fn literal_pattern(&self) -> Result<Option<Regex>> {
        if self.kind == Kind::Split {
            return Ok(None);
        }
        match self.args.get(1) {
            Some(Expr::Literal(Value::Text(pattern))) => self.compile(pattern).map(Some),
            _ => Ok(None),
        }
    }

    pub(super) fn ty(&self) -> Type {
        match self.kind {
            Kind::Matches | Kind::Full => Type::Bool,
            Kind::All | Kind::Split | Kind::SplitRegex => Type::Text.list(),
            _ => Type::Text,
        }
    }

    fn compile(&self, pattern: &str) -> Result<Regex> {
        let mut source = if self.options.literal {
            regex::escape(pattern)
        } else {
            re2_pattern(pattern)?
        };
        if self.kind == Kind::Full {
            // An unmatched ')' followed by '(' could otherwise escape the wrapper.
            if source.contains(')') {
                RegexBuilder::new(&source)
                    .octal(true)
                    .build()
                    .map_err(|e| e.to_string())?;
            }
            source = format!(r"\A(?:{source})\z");
        }
        RegexBuilder::new(&source)
            .case_insensitive(self.options.insensitive)
            .dot_matches_new_line(self.options.dot_nl)
            .octal(true)
            .build()
            .map_err(|e| e.to_string().into())
    }

    pub(super) fn eval(&self, row: &[Value]) -> Result<Value> {
        // VALUES and defaults can evaluate expressions without a binding pass.
        let unbound = if self.compiled.is_none() {
            self.literal_pattern()?
        } else {
            None
        };
        let input = match self.args[0].eval(row)? {
            Value::Null => return Ok(Value::Null),
            Value::Text(s) => s,
            _ => return Err("expected regex input string".into()),
        };
        if matches!(self.kind, Kind::Split | Kind::SplitRegex) {
            return self.split(input, row, self.compiled.as_ref().or(unbound.as_ref()));
        }
        if self.kind == Kind::Escape {
            return Ok(Value::Text(quote_meta(&input)));
        }
        let third = match self.kind {
            Kind::Replace | Kind::All => self.args.get(2).map(|arg| arg.eval(row)).transpose()?,
            _ => None,
        };
        if matches!(third, Some(Value::Null)) {
            return Ok(Value::Null);
        }
        let dynamic;
        let re = if let Some(re) = self.compiled.as_ref().or(unbound.as_ref()) {
            re
        } else {
            dynamic = match self.args[1].eval(row)? {
                Value::Null => return Ok(Value::Null),
                Value::Text(p) => self.compile(&p)?,
                _ => return Err("expected regex pattern string".into()),
            };
            &dynamic
        };
        match self.kind {
            Kind::Matches | Kind::Full => Ok(Value::Bool(re.is_match(&input))),
            Kind::Extract => {
                if let Some(group) = self.group.filter(|&g| g < re.captures_len())
                    && let Some(caps) = re.captures(&input)
                {
                    return Ok(Value::Text(
                        caps.get(group).map_or("", |m| m.as_str()).into(),
                    ));
                }
                Ok(Value::Text(if self.options.keep {
                    input
                } else {
                    String::new()
                }))
            }
            Kind::All => {
                let group = match third {
                    None => 0,
                    Some(value) => value.implicit_int().ok_or("expected integer group")?,
                };
                extract_all(re, &input, group)
            }
            Kind::Replace => match third {
                Some(Value::Text(template)) => replace(re, &input, &template, self.options.global),
                _ => Err("expected regex replacement string".into()),
            },
            Kind::Escape | Kind::Split | Kind::SplitRegex => unreachable!(),
        }
    }

    fn split(&self, input: String, row: &[Value], compiled: Option<&Regex>) -> Result<Value> {
        let ty = Type::Text.list();
        let delimiter = match self.args[1].eval(row)? {
            Value::Null => return super::List::build(ty, vec![Value::Text(input)]),
            Value::Text(s) => s,
            _ => return Err("expected string delimiter".into()),
        };
        let mut parts = Vec::new();
        let mut budget = super::list::Budget::default();
        let mut emit = |part: &str| -> Result<()> {
            let value = Value::Text(part.to_owned());
            budget.charge(&value)?;
            parts.push(value);
            Ok(())
        };
        if delimiter.is_empty() {
            for (i, c) in input.char_indices() {
                emit(&input[i..i + c.len_utf8()])?;
            }
        } else if self.kind == Kind::SplitRegex {
            let dynamic;
            let re = if let Some(re) = compiled {
                re
            } else {
                dynamic = self.compile(&delimiter)?;
                &dynamic
            };
            let mut start = 0;
            // Keep anchors relative to the full input. An empty match at
            // the cursor consumes one character as a field, not a separator.
            while start < input.len()
                && let Some(m) = re.find_at(&input, start)
            {
                if m.end() == start {
                    let next = start + input[start..].chars().next().unwrap().len_utf8();
                    if next == input.len() {
                        break;
                    }
                    emit(&input[start..next])?;
                    start = next;
                } else {
                    emit(&input[start..m.start()])?;
                    start = m.end();
                }
            }
            emit(&input[start..])?;
        } else {
            for part in input.split(&delimiter) {
                emit(part)?;
            }
        }
        super::List::build(ty, parts)
    }
}

// Unlike captures_iter, DuckDB includes empty matches immediately after a nonempty match.
fn extract_all(re: &Regex, input: &str, group: i32) -> Result<Value> {
    let mut values = Vec::new();
    let mut pos = 0;
    if let Ok(index) = usize::try_from(group) {
        while let Some(caps) = re.captures_at(input, pos) {
            if index >= caps.len() {
                return Err(format!(
                    "Pattern has {} groups. Cannot access group {index}",
                    caps.len() - 1
                )
                .into());
            }
            values.push(
                caps.get(index)
                    .map_or(Value::Null, |m| Value::Text(m.as_str().to_owned())),
            );
            let whole = caps.get(0).unwrap();
            pos = whole.end();
            if whole.is_empty() {
                let Some(next) = input[pos..].chars().next() else {
                    break;
                };
                pos += next.len_utf8();
            }
        }
    }
    super::List::build(Type::Text.list(), values)
}

// RE2 rewrites use \0 through \9 and \\, not Rust regex's $ syntax.
fn replace(re: &Regex, input: &str, template: &str, global: bool) -> Result<Value> {
    let mut rewrite = String::new();
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        match c {
            '$' => rewrite.push_str("$$"),
            '\\' => match chars.next() {
                Some('\\') => rewrite.push('\\'),
                Some(d @ '0'..='9') if (d as usize - '0' as usize) < re.captures_len() => {
                    rewrite.push_str(&format!("${{{d}}}"));
                }
                _ => return Err("Invalid replacement string for regexp_replace".into()),
            },
            _ => rewrite.push(c),
        }
    }
    let result = if global {
        re.replace_all(input, rewrite.as_str())
    } else {
        re.replace(input, rewrite.as_str())
    };
    Ok(Value::Text(result.into_owned()))
}

fn quote_meta(input: &str) -> String {
    let mut result = String::new();
    for c in input.chars() {
        if c == '\0' {
            result.push_str(r"\x00");
        } else {
            if c.is_ascii() && !c.is_ascii_alphanumeric() && c != '_' {
                result.push('\\');
            }
            result.push(c);
        }
    }
    result
}

// RE2's Perl shorthand classes and word boundaries are ASCII even in UTF-8 mode.
fn re2_pattern(pattern: &str) -> Result<String> {
    let mut result = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            // RE2 has no class intersection or symmetric difference.
            if matches!(c, '&' | '~') {
                result.push('\\');
            }
            result.push(c);
            continue;
        }
        match chars.next() {
            Some(c @ ('<' | '>')) => result.push(c),
            Some('d') => result.push_str("[0-9]"),
            Some('D') => result.push_str("[^0-9]"),
            Some('w') => result.push_str("[0-9A-Za-z_]"),
            Some('W') => result.push_str("[^0-9A-Za-z_]"),
            Some('s') => result.push_str("[ \t\n\r\x0c]"),
            Some('S') => result.push_str("[^ \t\n\r\x0c]"),
            Some('b') => result.push_str(r"(?-u:\b)"),
            Some('B') => result.push_str(r"(?-u:\B)"),
            Some('Q') => {
                let literal = chars.as_str();
                let (quoted, rest) = literal.split_once(r"\E").unwrap_or((literal, ""));
                result.push_str(&regex::escape(quoted));
                chars = rest.chars();
            }
            Some(d @ '1'..='7') if !matches!(chars.clone().next(), Some('0'..='7')) => {
                return Err(format!("invalid escape sequence: \\{d}").into());
            }
            Some(c) if c.is_ascii_whitespace() => result.push_str(&format!(r"\x{:02X}", c as u8)),
            Some(other) => {
                result.push('\\');
                result.push(other);
            }
            None => result.push('\\'),
        }
    }
    Ok(result)
}

use super::{Catalog, HashSet, Output, Parser, Result, Table, Token, Type, Value};

#[derive(Clone, Default)]
pub(super) struct Scan {
    path: String,
    auto_detect: bool,
    header: Option<bool>,
    delimiter: Option<char>,
    quote: Option<char>,
    escape: Option<char>,
    new_line: Option<&'static str>,
    skip: usize,
    all_varchar: bool,
    quoted_nulls: bool,
    null: String,
    columns: Vec<(String, Type)>,
}

impl Parser {
    fn csv_string(&mut self) -> Result<String> {
        match self.tokens.next() {
            Some(Token::SingleQuotedString(s)) => Ok(s),
            _ => Err("expected CSV string literal".into()),
        }
    }

    fn csv_marker(&mut self) -> Result<Option<char>> {
        match self.csv_string()?.as_bytes() {
            [] => Ok(None),
            [byte] if !matches!(byte, b'\r' | b'\n' | 0) => Ok(Some(char::from(*byte))),
            _ => Err("expected empty or single-byte CSV quote or escape".into()),
        }
    }

    fn csv_bool(&mut self) -> Result<bool> {
        if self.keyword("true") || self.eat(Token::Number("1".into(), false)) {
            Ok(true)
        } else if self.keyword("false") || self.eat(Token::Number("0".into(), false)) {
            Ok(false)
        } else {
            Err("expected CSV boolean".into())
        }
    }

    pub(super) fn csv_scan(&mut self) -> Result<Scan> {
        let mut scan = Scan {
            path: self.csv_string()?,
            quote: Some('"'),
            auto_detect: true,
            quoted_nulls: true,
            ..Scan::default()
        };
        let mut seen = HashSet::new();
        while self.eat(Token::Comma) {
            let mut key = self.ident()?;
            if matches!(key.as_str(), "sep" | "delimiter") {
                key = "delim".into();
            }
            if !seen.insert(key.clone()) {
                return Err("duplicate CSV option".into());
            }
            self.expect(Token::Eq)?;
            match key.as_str() {
                "header" => scan.header = Some(self.csv_bool()?),
                "auto_detect" => scan.auto_detect = self.csv_bool()?,
                "all_varchar" => scan.all_varchar = self.csv_bool()?,
                "allow_quoted_nulls" => scan.quoted_nulls = self.csv_bool()?,
                "nullstr" => scan.null = self.csv_string()?,
                "skip" => scan.skip = self.nonnegative_integer()?,
                "quote" => scan.quote = self.csv_marker()?,
                "escape" => scan.escape = self.csv_marker()?,
                "new_line" => {
                    scan.new_line = Some(match self.csv_string()?.as_str() {
                        "\\n" | "\n" => "\n",
                        "\\r" | "\r" => "\r",
                        "\\r\\n" | "\r\n" => "\r\n",
                        _ => return Err("invalid CSV new_line".into()),
                    });
                }
                "delim" => {
                    let delim = self.csv_string()?;
                    scan.delimiter = Some(match delim.as_str() {
                        "\\t" => '\t',
                        s if s.chars().count() == 1 && !s.contains(['\r', '\n', '\0']) => {
                            s.chars().next().unwrap()
                        }
                        _ => return Err("expected one CSV delimiter".into()),
                    });
                }
                "columns" => {
                    self.expect(Token::LBrace)?;
                    let mut names = HashSet::new();
                    loop {
                        let name = self.csv_string()?.to_ascii_lowercase();
                        if name.is_empty() || !names.insert(name.clone()) {
                            return Err("invalid CSV column name".into());
                        }
                        self.expect(Token::Colon)?;
                        let ty = Type::parse(&self.csv_string()?)?;
                        scan.columns.push((name, ty));
                        if !self.eat(Token::Comma) {
                            break;
                        }
                    }
                    self.expect(Token::RBrace)?;
                }
                _ => return Err(format!("unsupported CSV option {key}")),
            }
        }
        self.expect(Token::RParen)?;
        if !scan.auto_detect {
            if scan.columns.is_empty() {
                return Err("CSV columns required without detection".into());
            }
            scan.header.get_or_insert(false);
            scan.delimiter.get_or_insert(',');
        }
        if !seen.contains("escape") {
            scan.escape = if scan.auto_detect {
                scan.quote
            } else {
                Some('"')
            };
        }
        if scan.delimiter.is_some()
            && (scan.delimiter == scan.quote || scan.delimiter == scan.escape)
        {
            return Err("CSV delimiter conflicts with quote or escape".into());
        }
        if scan.all_varchar && !scan.columns.is_empty() {
            return Err("cannot combine columns and all_varchar".into());
        }
        Ok(scan)
    }
}

type Record = Vec<Option<String>>;

const DELIMITERS: [char; 4] = [',', ';', '|', '\t'];

impl Scan {
    pub(super) fn declared_names(&self) -> Option<Vec<String>> {
        (!self.columns.is_empty())
            .then(|| self.columns.iter().map(|(name, _)| name.clone()).collect())
    }

    fn records(&self, input: &str) -> Result<(usize, Vec<Record>)> {
        let result = self.scan_records(input, self.delimiter, false);
        if result.is_ok() || self.delimiter.is_some() {
            return result;
        }
        // Prefer a consistent dialect that preserves every record over one
        // that treats the first single-field record as a preamble.
        for preamble in [false, true] {
            if preamble && (self.header == Some(true) || self.skip != 0 || !self.columns.is_empty())
            {
                break;
            }
            for candidate in DELIMITERS {
                if self.separator(candidate, None)
                    && let Ok((0, rows)) = self.scan_records(input, Some(candidate), preamble)
                    && rows.len() >= 2
                    && rows[0].len() > 1
                {
                    return Ok((0, rows));
                }
            }
        }
        result
    }

    fn scan_records(
        &self,
        input: &str,
        mut delim: Option<char>,
        mut preamble: bool,
    ) -> Result<(usize, Vec<Record>)> {
        let mut leading_blanks = 0;
        let mut chars = input.chars().peekable();
        let mut records: Vec<Record> = Vec::new();
        let mut fields = 0;
        while chars.peek().is_some() {
            let blank = matches!(chars.peek(), Some('\r' | '\n'));
            let mut row = vec![];
            loop {
                fields += 1;
                if fields > 200_000 || row.len() >= 2048 {
                    return Err("CSV field limit".into());
                }
                let mut value = String::new();
                if delim != Some(' ') && self.quote != Some(' ') && chars.next_if_eq(&' ').is_some()
                {
                    value.push(' ');
                }
                let quoted = chars.next_if(|&c| Some(c) == self.quote).is_some();
                if quoted {
                    value.clear();
                    loop {
                        match chars.next() {
                            Some(c) if Some(c) == self.quote => {
                                if self.escape != self.quote || chars.next_if_eq(&c).is_none() {
                                    break;
                                }
                                value.push(c);
                            }
                            Some(c) if Some(c) == self.escape => {
                                value.push(chars.next().ok_or("dangling CSV escape")?);
                            }
                            Some(c) => value.push(c),
                            None => return Err("unterminated CSV quote".into()),
                        }
                    }
                    if delim != Some(' ') {
                        while chars.next_if_eq(&' ').is_some() {}
                    }
                } else {
                    while let Some(c) =
                        chars.next_if(|&c| !self.separator(c, delim) && !matches!(c, '\n' | '\r'))
                    {
                        value.push(c);
                    }
                }
                let null = value == self.null && (!quoted || self.quoted_nulls);
                row.push((!null).then_some(value));
                match chars.next() {
                    Some(c) if self.separator(c, delim) => {
                        delim = Some(c);
                        continue;
                    }
                    Some(c @ ('\r' | '\n')) => {
                        let ending = if c == '\n' {
                            "\n"
                        } else if chars.next_if_eq(&'\n').is_some() {
                            "\r\n"
                        } else {
                            "\r"
                        };
                        if self.new_line.is_some_and(|expected| expected != ending) {
                            return Err("unexpected CSV line ending".into());
                        }
                    }
                    None => {}
                    _ => return Err("invalid character after CSV quote".into()),
                }
                break;
            }
            if !blank && delim.is_none() {
                // A single-field first record still fixes the dialect for later rows.
                delim = DELIMITERS.into_iter().find(|&c| self.separator(c, None));
            }
            if preamble {
                if blank {
                    continue;
                }
                preamble = false;
                if row.len() != 1 {
                    return Err("expected single-field CSV preamble".into());
                }
                continue;
            }
            if !blank || self.columns.len() == 1 || records.first().is_some_and(|r| r.len() == 1) {
                if !self.columns.is_empty() && row.len() != self.columns.len() {
                    return Err("wrong CSV column count".into());
                }
                if records
                    .first()
                    .is_some_and(|first| first.len() != row.len())
                {
                    return Err("inconsistent CSV width".into());
                }
                if blank && records.len() == leading_blanks {
                    leading_blanks += 1;
                }
                records.push(row);
            }
        }
        Ok((leading_blanks, records))
    }

    fn separator(&self, c: char, delim: Option<char>) -> bool {
        match delim {
            Some(d) => c == d,
            None => DELIMITERS.contains(&c) && Some(c) != self.quote && Some(c) != self.escape,
        }
    }

    fn declared_schema(&self) -> Table {
        let (names, types) = self.columns.iter().cloned().unzip();
        Table {
            types,
            data: Output {
                names,
                rows: vec![],
            },
        }
    }

    pub(super) fn read(&self, catalog: &Catalog) -> Result<Table> {
        let reader = catalog.csv.as_ref().ok_or("CSV fixtures disabled")?;
        let input = reader(&self.path)?;
        if catalog.schema_only && !self.auto_detect {
            return Ok(self.declared_schema());
        }
        let input = input.strip_prefix('\u{feff}').unwrap_or(&input);
        if input.contains('\0') {
            return Err("invalid CSV text".into());
        }
        let mut input = input;
        for _ in 0..self.skip {
            let (line, rest) = input.split_once(['\r', '\n']).ok_or("CSV skip past end")?;
            input = if input.as_bytes()[line.len()] == b'\r' {
                rest.strip_prefix('\n').unwrap_or(rest)
            } else {
                rest
            };
        }
        let (leading_blanks, records) = self.records(input)?;
        if records.is_empty() && !self.columns.is_empty() && self.header != Some(true) {
            return Ok(self.declared_schema());
        }
        // Leading empty lines in a one-column file are data only without a header.
        let first = records
            .get(leading_blanks)
            .or_else(|| records.first())
            .ok_or("empty CSV fixture")?;
        let width = first.len();
        let header = self.header.unwrap_or_else(|| {
            if first.iter().zip(&self.columns).all(|(cell, (name, _))| {
                cell.as_ref()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case(name))
            }) && width == self.columns.len()
            {
                return true;
            }
            first.iter().flatten().all(|s| infer(s) == Type::Text)
                && (self.columns.is_empty()
                    || first.iter().zip(&self.columns).any(|(cell, (_, ty))| {
                        cell.as_ref()
                            .is_some_and(|s| Value::Text(s.clone()).cast(*ty).is_err())
                    }))
        });
        let start = if header { leading_blanks + 1 } else { 0 };
        if start > records.len() {
            return Err("missing CSV header".into());
        }
        let (names, types): (Vec<_>, Vec<_>) = if !self.columns.is_empty() {
            self.columns.iter().cloned().unzip()
        } else {
            let mut seen = std::collections::HashMap::new();
            let mut names = vec![];
            let digits = (width - 1).to_string().len();
            for (i, field) in first.iter().enumerate() {
                let name = field
                    .as_deref()
                    .filter(|s| header && !s.trim().is_empty())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| format!("column{i:0digits$}"));
                let mut unique = name.clone();
                while seen.contains_key(&unique) {
                    let suffix = seen.get_mut(&name).unwrap();
                    *suffix += 1;
                    unique = format!("{name}_{suffix}");
                }
                seen.insert(unique.clone(), 0);
                names.push(unique);
            }
            let mut types = vec![Type::Null; width];
            if !self.all_varchar {
                for row in &records[start..] {
                    for (ty, cell) in types.iter_mut().zip(row) {
                        if let Some(s) = cell {
                            *ty = ty.common(infer(s));
                        }
                    }
                }
            }
            for ty in &mut types {
                if matches!(ty, Type::Null | Type::Mixed) {
                    *ty = Type::Text;
                }
            }
            (names, types)
        };
        if catalog.schema_only {
            return Ok(Table {
                types,
                data: Output {
                    names,
                    rows: vec![],
                },
            });
        }
        let mut rows = vec![];
        for record in records.into_iter().skip(start) {
            let mut row = vec![];
            for (cell, ty) in record.into_iter().zip(&types) {
                row.push(match cell {
                    None => Value::Null,
                    Some(s) if *ty == Type::Bool && s.trim().eq_ignore_ascii_case("true") => {
                        Value::Bool(true)
                    }
                    Some(s) if *ty == Type::Bool && s.trim().eq_ignore_ascii_case("false") => {
                        Value::Bool(false)
                    }
                    Some(s) => Value::Text(s).cast(*ty).map_err(|_| "invalid CSV value")?,
                });
            }
            rows.push(row);
        }
        Ok(Table {
            types,
            data: Output { names, rows },
        })
    }
}

fn infer(s: &str) -> Type {
    let s = s.trim();
    let digits = s.strip_prefix('-').unwrap_or(s);
    if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false") {
        Type::Bool
    } else if s.starts_with('+')
        || (digits.starts_with('0') && digits.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
    {
        Type::Text
    } else if s.parse::<i32>().is_ok() {
        Type::Int
    } else if s.contains(['.', 'E', 'e']) && s.parse::<f64>().is_ok() {
        Type::Double
    } else {
        Type::Text
    }
}

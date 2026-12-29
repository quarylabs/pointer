use super::{Output, Session};

// Plain diagnostics quote the original source line, including malformed bytes.
type ByteResult<T> = Result<T, Vec<u8>>;

impl Session {
    /// Validate a complete batch before parsing. Errors can contain non-UTF-8 source.
    pub fn execute_bytes(&mut self, sql: &[u8]) -> ByteResult<Vec<Output>> {
        let sql = self.validate_sql(sql)?;
        self.execute(sql).map_err(String::into_bytes)
    }

    /// Like execute_one, with raw SQL and raw diagnostic bytes.
    pub fn execute_one_bytes(&mut self, sql: &[u8]) -> ByteResult<Output> {
        let sql = self.validate_sql(sql)?;
        self.execute_one(sql).map_err(String::into_bytes)
    }

    fn validate_sql<'a>(&mut self, sql: &'a [u8]) -> ByteResult<&'a str> {
        std::str::from_utf8(sql).map_err(|error| {
            self.abort();
            diagnostic(sql, error.valid_up_to(), self.errors_as_json)
        })
    }
}

// Rust identifies the start of the first invalid sequence. DuckDB points
// at a bad continuation instead, unless the sequence itself is truncated.
fn diagnostic(sql: &[u8], start: usize, json: bool) -> Vec<u8> {
    let width = match sql[start] {
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 0,
    };
    let (pos, reason) = if width == 0 || sql.len() - start < width {
        (start, "byte sequence mismatch")
    } else if let Some(i) = (1..width).find(|i| sql[start + i] & 0xc0 != 0x80) {
        (start + i, "byte sequence mismatch")
    } else {
        (start, "invalid unicode")
    };
    let message = format!("Invalid UTF-8 in query ({reason})");
    if json {
        return format!(
            r#"{{"exception_type":"Parser","exception_message":"{message}","location":"[{pos},0]","position":"{pos}","error_subtype":"SYNTAX_ERROR"}}"#
        ).into_bytes();
    }

    let mut line = 1;
    let mut begin = 0;
    for (i, &byte) in sql[..pos].iter().enumerate() {
        if matches!(byte, b'\r' | b'\n') {
            if byte != b'\n' || i == 0 || sql[i - 1] != b'\r' {
                line += 1;
            }
            begin = i + 1;
        }
    }
    let source = sql[begin..]
        .split(|b| matches!(b, b'\r' | b'\n'))
        .next()
        .unwrap();
    let label = format!("LINE {line}: ");
    let mut out = format!("Parser Error: {message}\n\n{label}").into_bytes();
    out.extend_from_slice(source);
    out.push(b'\n');
    out.extend(std::iter::repeat_n(b' ', label.len() + pos - begin));
    out.push(b'^');
    out
}

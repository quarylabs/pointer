//! Run each file in a fresh, resource-limited copy of this executable.
use pointer::{Error, Output, Session, Value};
use std::{
    collections::HashMap,
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

// DuckDB also uses <REGEX> with literal phrases separated by .*. Accept only
// that subset, anchored to a class and a detail, or the complete detail.
fn diagnostic_pattern(pattern: &str, class: &str, detail: &str) -> bool {
    let body = pattern.strip_prefix(".*").unwrap_or(pattern);
    let Some((prefix, rest)) = body.split_once(".*") else {
        return pattern.starts_with(".*") && body == detail && literal(body);
    };
    if prefix == detail && pattern.starts_with(".*") && rest.is_empty() && literal(prefix) {
        return true;
    }
    if prefix != class {
        return false;
    }
    let phrase = rest.strip_suffix(".*").unwrap_or(rest);
    if !literal(phrase) || phrase.split_whitespace().count() < 2 {
        return false;
    }
    detail.match_indices(phrase).any(|(i, _)| {
        let end = i + phrase.len();
        (i == 0 || detail[..i].ends_with(' '))
            && (end == detail.len() || (rest.ends_with(".*") && detail[end..].starts_with(' ')))
    })
}

fn literal(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b' ')
}

fn verified_error(error: &Error, expected: &str) -> bool {
    let Some((class, detail)) = error.numeric_diagnostic() else {
        return false;
    };
    if matches!(error, Error::Overflow(_))
        && matches!(expected, "Overflow" | "Out of Range Error: Overflow")
    {
        return true;
    }
    if matches!(error, Error::InvalidNumericText) && expected == "invalid numeric cast" {
        return true;
    }
    if matches!(error, Error::DecimalConversion(_)) {
        if expected == "Could not cast value" && detail.starts_with("Could not cast value ") {
            return true;
        }
        if let Some(body) = expected
            .strip_prefix("<REGEX>:Conversion Error.*")
            .and_then(|s| s.strip_suffix(".*"))
            && let Some((first, last)) = body.split_once(".*")
            && literal(first)
            && first.split_whitespace().count() >= 2
            && literal(last)
            && last
                .split_whitespace()
                .next()
                .is_some_and(|word| word.len() >= 2)
            && let Some(rest) = detail.strip_prefix(first)
        {
            return rest.starts_with(' ')
                && rest.match_indices(last).any(|(i, _)| {
                    rest[..i].ends_with(' ')
                        && rest[i + last.len()..]
                            .chars()
                            .next()
                            .is_none_or(|c| !c.is_ascii_alphanumeric())
                });
        }
    }
    match expected.strip_prefix("<REGEX>:") {
        Some(pattern) => diagnostic_pattern(pattern, class, detail),
        None => expected == detail || expected == class || expected == error.to_string(),
    }
}

fn compare(header: &[&str], result: Output, expected: &[&str]) -> Result<(), String> {
    let ["query", types, order @ ..] = header else {
        return Err("bad query".into());
    };
    if types.is_empty()
        || !types.chars().all(|c| "IRT".contains(c))
        || !matches!(order, [] | ["nosort"] | ["rowsort" | "sort"])
    {
        return Err("unsupported query options".into());
    }
    let width = types.len();
    if result.names.len() != width {
        return Err(format!(
            "expected {width} columns, got {}",
            result.names.len()
        ));
    }
    let mut wanted: Vec<Vec<_>> = expected.iter().map(|s| s.split('\t').collect()).collect();
    // SQLLogicTest also permits one value per line in row-major order.
    if width > 1 && wanted.iter().all(|r| r.len() == 1) && expected.len().is_multiple_of(width) {
        wanted = expected.chunks_exact(width).map(<[_]>::to_vec).collect();
    }
    if wanted.iter().any(|r| r.len() != width) {
        return Err("unsupported expected row width".into());
    }
    let mut rows = result.rows;
    if rows.len() != wanted.len() {
        return Err(format!(
            "expected {} rows, got {}",
            wanted.len(),
            rows.len()
        ));
    }
    if matches!(order, ["rowsort" | "sort"]) {
        wanted.sort();
        rows.sort_by_cached_key(|r| r.iter().map(ToString::to_string).collect::<Vec<_>>())
    }
    for (i, (row, target)) in rows.iter().zip(wanted).enumerate() {
        if row.len() != width {
            return Err("bad output width".into());
        }
        for (j, (v, s)) in row.iter().zip(target).enumerate() {
            let equal = match v {
                // DuckDB ApproxEqual (src/common/types.cpp; see LICENSE.duckdb).
                Value::Float(n) => s.parse::<f32>().is_ok_and(|x| {
                    x == *n
                        || (x.is_nan() && n.is_nan())
                        || (x.is_finite()
                            && n.is_finite()
                            && (x - n).abs() <= (f64::from(n.abs()) * 0.01 + 1e-8) as f32)
                }),
                Value::Real(n) => s.parse::<f64>().is_ok_and(|x| {
                    x == *n
                        || (n.is_nan() && x.is_nan())
                        || (x.is_finite()
                            && n.is_finite()
                            && (x - n).abs() <= n.abs() * 0.01 + 1e-8)
                }),
                Value::Decimal(d) => {
                    // Compare exact decimal values, ignoring only fractional padding.
                    fn normalized(s: &str) -> &str {
                        if let Some((whole, frac)) = s.split_once('.')
                            && !frac.is_empty()
                            && frac.bytes().all(|b| b.is_ascii_digit())
                        {
                            let trimmed = s.trim_end_matches('0');
                            return if trimmed.ends_with('.') {
                                whole
                            } else {
                                trimmed
                            };
                        }
                        s
                    }
                    normalized(&d.to_string()) == normalized(s)
                }
                Value::Bool(b) => {
                    s.eq_ignore_ascii_case(if *b { "true" } else { "false" })
                        || s == if *b { "1" } else { "0" }
                }
                Value::TinyInt(n) => s.parse::<i8>() == Ok(*n),
                Value::SmallInt(n) => s.parse::<i16>() == Ok(*n),
                Value::Int(n) => s.parse::<i32>() == Ok(*n),
                Value::BigInt(n) => s.parse::<i64>() == Ok(*n),
                Value::HugeInt(n) => s.parse::<i128>() == Ok(*n),
                Value::UTinyInt(n) => s.parse::<u8>() == Ok(*n),
                Value::USmallInt(n) => s.parse::<u16>() == Ok(*n),
                Value::UInt(n) => s.parse::<u32>() == Ok(*n),
                Value::UBigInt(n) => s.parse::<u64>() == Ok(*n),
                Value::UHugeInt(n) => s.parse::<u128>() == Ok(*n),
                Value::Text(t) if t.is_empty() => s == "(empty)",
                _ => v.to_string() == s,
            };
            if !equal {
                return Err(format!(
                    "row {} column {}: expected {s:?}, got {v}",
                    i + 1,
                    j + 1
                ));
            }
        }
    }
    Ok(())
}

struct Loop<'a> {
    start: usize,
    binding: Binding<'a>,
    remaining: Box<dyn ExactSizeIterator<Item = String> + 'a>,
}

#[derive(Clone)]
struct Binding<'a> {
    names: &'a str,
    value: String,
}

// Type collections in pinned DuckDB LoopCommand::ForEachTokenReplace (LICENSE.duckdb).
fn tokens<'a>(args: &[&'a str]) -> Result<Vec<&'a str>, String> {
    const TYPES: &[&str] = &[
        "tinyint",
        "smallint",
        "integer",
        "bigint",
        "hugeint",
        "utinyint",
        "usmallint",
        "uinteger",
        "ubigint",
        "uhugeint",
        "float",
        "double",
        "bool",
        "interval",
        "varchar",
    ];
    let mut values = vec![];
    for &arg in args {
        match arg.to_ascii_lowercase().as_str() {
            "<signed>" => values.extend_from_slice(&TYPES[..5]),
            "<unsigned>" => values.extend_from_slice(&TYPES[5..10]),
            "<integral>" => values.extend_from_slice(&TYPES[..10]),
            "<numeric>" => values.extend_from_slice(&TYPES[..12]),
            "<alltypes>" => values.extend_from_slice(TYPES),
            "<" | "<=" | "<>" => values.push(arg),
            _ if arg.starts_with(['<', '!'])
                || [
                    "{TEST_DIR}",
                    "{TEMP_DIR}",
                    "{TEMP_DIR_ABSOLUTE}",
                    "{DATA_DIR}",
                    "{WORKING_DIR}",
                    "{BUILD_DIRECTORY}",
                    "__BUILD_DIRECTORY__",
                ]
                .iter()
                .any(|key| arg.contains(key)) =>
            {
                return Err(format!("unsupported foreach token: {arg}"));
            }
            _ => values.push(arg),
        }
    }
    Ok(values)
}

impl<'a> Loop<'a> {
    fn new(start: usize, header: &[&'a str]) -> Result<Self, String> {
        let mut remaining: Box<dyn ExactSizeIterator<Item = String>> = match header {
            ["loop" | "concurrentloop", _, first, end] => {
                let bound = |s: &str| {
                    s.parse::<i32>()
                        .ok()
                        .filter(|n| *n >= 0)
                        .ok_or("invalid loop bound")
                };
                Box::new((bound(first)?..bound(end)?).map(|i| i.to_string()))
            }
            ["foreach", _, args @ ..] => Box::new(tokens(args)?.into_iter().map(str::to_owned)),
            _ => return Err("invalid loop header".into()),
        };
        let names = header[1];
        if names
            .split(',')
            .any(|n| n.is_empty() || n.contains(['{', '}']))
        {
            return Err("invalid loop variable".into());
        }
        let value = remaining.next().ok_or("empty loop")?;
        Ok(Self {
            start,
            binding: Binding { names, value },
            remaining,
        })
    }
}

impl Binding<'_> {
    fn substitute(&self, sql: &mut String) -> Result<(), String> {
        let values = if self.names.contains(',') {
            self.value.split(',').collect::<Vec<_>>()
        } else {
            vec![self.value.as_str()]
        };
        if values.len() != self.names.split(',').count() || values.contains(&"") {
            return Err("wrong number of foreach values".into());
        }
        for (name, value) in self.names.split(',').zip(values) {
            *sql = sql
                .replace(&format!("${{{name}}}"), value)
                .replace(&format!("{{{name}}}"), value);
        }
        Ok(())
    }
}

#[derive(Default)]
struct Connections {
    default: Session,
    named: HashMap<String, Session>,
    parallel: bool,
}

impl Connections {
    fn load(&mut self, path: &str, bindings: &[Binding<'_>]) -> Result<(), String> {
        // Validate a logical label only. Never construct a filesystem path.
        let mut name = path
            .strip_prefix("{TEST_DIR}/")
            .ok_or("unsupported temporary database name")?
            .to_owned();
        for binding in bindings {
            binding.substitute(&mut name)?;
        }
        let valid = name.rsplit_once('.').is_some_and(|(stem, ext)| {
            matches!(ext, "db" | "duckdb")
                && stem.split('.').all(|part| {
                    !part.is_empty()
                        && part
                            .chars()
                            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
                })
        });
        if !valid {
            return Err("unsupported temporary database name".into());
        }
        self.replace(Session::load_temporary)
    }

    fn replace(&mut self, reopen: fn(Session) -> Result<Session, String>) -> Result<(), String> {
        if self.parallel {
            return Err("database lifecycle in concurrentloop".into());
        }
        self.named.clear();
        self.default = reopen(std::mem::take(&mut self.default))?;
        Ok(())
    }

    fn select<'a>(
        &mut self,
        header: &'a [&'a str],
    ) -> Result<(&mut Session, &'a [&'a str]), String> {
        // DuckDB reserves the query connection slot for sort styles first.
        let name = match header {
            ["query", _, "none"] => return Ok((&mut self.default, &header[..2])),
            ["query", _, "nosort" | "rowsort" | "sort" | "valuesort"] => {
                return Ok((&mut self.default, header));
            }
            ["query", _, name] | ["statement", "ok" | "error", name] => *name,
            _ => return Ok((&mut self.default, header)),
        };
        if self.parallel {
            return Err("named connection in concurrentloop".into());
        }
        let db = self
            .named
            .entry(name.to_owned())
            .or_insert_with(|| self.default.connect());
        Ok((db, &header[..2]))
    }
}

fn record(
    connections: &mut Connections,
    header: &[&str],
    lines: &[&str],
    bindings: &[Binding<'_>],
) -> Result<(), String> {
    let (db, header) = connections.select(header)?;
    let body = &lines[1..];
    let (sql, expected) = match body.iter().position(|s| *s == "----") {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let mut sql = sql.join("\n");
    for frame in bindings {
        frame.substitute(&mut sql)?;
    }
    match header {
        ["query", ..] => compare(
            header,
            db.execute_one(&sql)?,
            expected.ok_or("missing ----")?,
        ),
        ["statement", "ok"] if expected.is_none() => db.execute_one(&sql).map(|_| ()),
        ["statement", "error"] => {
            // Only accept explicitly checked execution errors, never parse/feature failures.
            let err = db
                .execute_one_detailed(&sql)
                .err()
                .ok_or("expected error")?;
            if let Some([wanted]) = expected
                && verified_error(&err, wanted)
            {
                Ok(())
            } else {
                Err(format!("unverified expected error: {err}"))
            }
        }
        _ => Err(format!("unsupported directive: {}", lines[0])),
    }
}

fn require(name: &str) -> Result<(), String> {
    let present = match name.to_ascii_lowercase().as_str() {
        "64bit" => cfg!(target_pointer_width = "64"),
        "linux" => cfg!(target_os = "linux"),
        "windows" => cfg!(windows),
        "notwindows" => !cfg!(windows),
        "notmingw" => !cfg!(all(windows, target_env = "gnu")),
        "notmusl" => !cfg!(target_env = "musl"),
        // Storage and restarts are explicit, never forced between queries.
        "skip_reload" | "noforcestorage" | "no_force_storage" => return Ok(()),
        _ => return Err(format!("unsupported requirement: {name}")),
    };
    if present {
        Ok(())
    } else {
        Err(format!("unmet requirement: {name}"))
    }
}

fn run(input: &str) -> (usize, usize, String) {
    let lines: Vec<_> = input.lines().collect();
    let mut records = vec![];
    for mut block in lines.split(|s| s.trim().is_empty()) {
        while let Some(start) = block.iter().position(|s| !s.trim_start().starts_with('#')) {
            block = &block[start..];
            // A comment can terminate a single-line directive without a blank line.
            if matches!(
                block[0].split_ascii_whitespace().next(),
                Some(
                    "loop"
                        | "concurrentloop"
                        | "foreach"
                        | "endloop"
                        | "require"
                        | "load"
                        | "restart"
                )
            ) && block.get(1).is_some_and(|s| s.starts_with('#'))
            {
                records.push(&block[..1]);
                block = &block[1..];
            } else {
                records.push(block);
                break;
            }
        }
    }

    if records.is_empty() {
        return (0, 0, "empty".into());
    }
    match execute(&records, 0..records.len(), Connections::default(), vec![]) {
        Ok(()) => (records.len(), records.len(), "PASS".into()),
        Err((i, message)) if i == records.len() => (i, i, message),
        Err((i, message)) => (i, records.len(), format!("record {}: {message}", i + 1)),
    }
}

type Execution = Result<(), (usize, String)>;

fn failure(i: usize, bindings: &[Binding<'_>], message: &str) -> (usize, String) {
    let mut status = String::new();
    for binding in bindings {
        status.push_str(&format!("{}={}: ", binding.names, binding.value));
    }
    status.push_str(message);
    (i, status)
}

fn execute<'a>(
    records: &[&[&'a str]],
    range: std::ops::Range<usize>,
    mut db: Connections,
    mut bindings: Vec<Binding<'a>>,
) -> Execution {
    let mut loops = vec![];
    let mut last_sql = None;
    let mut i = range.start;
    while i < range.end {
        let lines = records[i];
        let header: Vec<_> = lines[0].split_ascii_whitespace().collect();
        let single_line = lines.len() == 1;
        let result = match header.as_slice() {
            ["load", path] if single_line => db.load(path, &bindings),
            ["restart"] if single_line => db.replace(Session::restart),
            ["require", name] if single_line => require(name),
            ["concurrentloop", ..] if db.parallel => Err("nested concurrentloop".into()),
            ["concurrentloop", ..] if single_line => {
                let frame = Loop::new(i, &header).map_err(|e| failure(i, &bindings, &e))?;
                let end = loop_end(records, i).map_err(|e| failure(i, &bindings, e))?;
                concurrent(&db.default, frame, &bindings, |session, inherited| {
                    let worker = Connections {
                        default: session,
                        named: HashMap::new(),
                        parallel: true,
                    };
                    execute(records, i + 1..end, worker, inherited)
                })?;
                last_sql = Some(i);
                i = end;
                Ok(())
            }
            ["loop" | "foreach", ..] if single_line => Loop::new(i, &header).map(|frame| {
                bindings.push(frame.binding);
                loops.push((frame.start, frame.remaining));
            }),
            ["endloop"] if single_line => match loops.last_mut() {
                None => Err("unmatched endloop".into()),
                Some((start, _)) if last_sql <= Some(*start) => Err("empty loop body".into()),
                Some((start, remaining)) => {
                    if let Some(value) = remaining.next() {
                        bindings.last_mut().unwrap().value = value;
                        i = *start;
                    } else {
                        loops.pop();
                        bindings.pop();
                    }
                    Ok(())
                }
            },
            _ => record(&mut db, &header, lines, &bindings).map(|()| last_sql = Some(i)),
        };
        result.map_err(|e| failure(i, &bindings, &e))?;
        i += 1;
    }
    if let Some((start, _)) = loops.first() {
        return Err((*start, "missing endloop".into()));
    }
    if last_sql.is_none() {
        if db.parallel {
            return Err(failure(range.start - 1, &bindings, "empty loop body"));
        }
        return Err((range.end, "no SQL records".into()));
    }
    db.named.clear();
    db.default.close().map_err(|e| (range.end, e))
}

fn loop_end(records: &[&[&str]], start: usize) -> Result<usize, &'static str> {
    let mut depth = 0;
    for (i, lines) in records.iter().enumerate().skip(start + 1) {
        if lines.len() != 1 {
            continue;
        }
        let mut header = lines[0].split_ascii_whitespace();
        match header.next() {
            Some("concurrentloop") => return Err("nested concurrentloop"),
            Some("loop" | "foreach") => depth += 1,
            Some("endloop") if header.next().is_none() => {
                if depth == 0 {
                    return if i == start + 1 {
                        Err("empty loop body")
                    } else {
                        Ok(i)
                    };
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    Err("missing endloop")
}

fn concurrent<'a>(
    db: &Session,
    frame: Loop<'a>,
    outer: &[Binding<'a>],
    body: impl Fn(Session, Vec<Binding<'a>>) -> Execution + Sync,
) -> Execution {
    // Bound simultaneous stacks within the worker budget. Never serialize overflow.
    const MAX_THREADS: usize = 64;
    let fail = |message: &str| failure(frame.start, outer, message);
    if frame.remaining.len() >= MAX_THREADS || frame.binding.names.contains(',') {
        return Err(fail("unsupported concurrentloop width or variable"));
    }
    // Release all connections together only after every spawn succeeds.
    let gate = std::sync::Mutex::new(false);
    std::thread::scope(|scope| {
        let mut ready = gate.lock().unwrap();
        let mut workers = vec![];
        for value in std::iter::once(frame.binding.value).chain(frame.remaining) {
            let mut bindings = outer.to_vec();
            bindings.push(Binding {
                names: frame.binding.names,
                value,
            });
            let session = db.connect();
            let (gate, body) = (&gate, &body);
            let worker = std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    if !*gate.lock().unwrap() {
                        return Err((frame.start, "concurrentloop cancelled".into()));
                    }
                    body(session, bindings)
                })
                .map_err(|e| fail(&format!("cannot spawn concurrentloop: {e}")))?;
            workers.push(worker);
        }
        *ready = true;
        drop(ready);
        // Join in binding order so scheduling doesn't select the diagnostic.
        let mut result = Ok(());
        for worker in workers {
            result = result.and(
                worker
                    .join()
                    .unwrap_or_else(|_| Err(fail("concurrentloop worker panicked"))),
            );
        }
        result
    })
}

fn inventory(dir: &Path, paths: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            inventory(&path, paths)?
        } else if matches!(
            path.extension().and_then(|s| s.to_str()),
            Some("test" | "test_slow")
        ) {
            paths.push(path)
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mut args = env::args_os().skip(1);
    let root = args.next().expect("score PATH_TO_TEST_SQL");
    if root == "--worker" {
        let input = match fs::read_to_string(args.next().unwrap()) {
            Ok(s) => s,
            Err(e) => {
                println!("0\t?\tread failure: {e}");
                return Ok(());
            }
        };
        let (passed, total, status) = run(&input);
        println!(
            "{passed}\t{total}\t{}",
            status
                .replace(['\t', '\r', '\n'], " ")
                .chars()
                .take(240)
                .collect::<String>()
        );
        return Ok(());
    }
    let root = Path::new(&root);
    let mut files = vec![];
    inventory(root, &mut files)?;
    files.sort();
    let mut counts = [(0, 0); 2];
    let exe = env::current_exe()?;
    println!("path\tpassed_records\trecord_blocks\tstatus");
    for path in files {
        let count = &mut counts[usize::from(path.extension().unwrap() == "test_slow")];
        count.1 += 1;
        let out = Command::new("timeout")
            // Keep glibc's per-thread arena reservations from crowding out worker stacks.
            .env("MALLOC_ARENA_MAX", "2")
            .args([
                "-s",
                "KILL",
                "3",
                "prlimit",
                "--as=268435456",
                "--cpu=2",
                "--core=0",
                "--",
            ])
            .arg(&exe)
            .arg("--worker")
            .arg(&path)
            .output()?;
        let line = if out.status.success() {
            String::from_utf8_lossy(&out.stdout).trim_end().to_string()
        } else {
            format!("0\t?\tworker failed or timed out: {}", out.status)
        };
        if line.split('\t').nth(2) == Some("PASS") {
            count.0 += 1
        }
        println!("{}\t{line}", path.strip_prefix(root).unwrap().display());
    }
    let [(a, b), (c, d)] = counts;
    eprintln!("test {a}/{b}; test_slow {c}/{d}; total {}/{}", a + c, b + d);
    if (b, d) != (6173, 905) {
        return Err(io::Error::other("wrong inventory"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_replaces_every_connection_and_only_restores_commits() {
        let input = "load {TEST_DIR}/one-2.db
# start fresh
statement ok
create table t(i int, s varchar default 'old')

statement ok writer
begin

statement ok writer
insert into t(i) values (1), (2)

statement ok writer
commit

statement ok
delete from t where i=1

statement ok writer
begin

statement ok writer
delete from t

statement ok
begin

statement ok
drop table t

restart

query IT writer
select * from t
----
2\told

statement ok writer
insert into t(i) values (3)

statement ok
alter table t rename to u

restart

query IT
select * from u order by i
----
2\told
3\told

load {TEST_DIR}/one-2.db

statement ok writer
create table u(k int)";
        assert_eq!(run(input).2, "PASS");
    }

    #[test]
    fn load_validates_the_expanded_label() {
        let run_loop = |name: &str| {
            run(&format!(
            "foreach x {name}\n\nload {{TEST_DIR}}/{{x}}.test.duckdb\n\nstatement ok\ncreate table t(i int)\n\nendloop"
        )).2
        };
        assert_eq!(run_loop("中文 another"), "PASS");
        assert_ne!(run_loop("../escape"), "PASS");
    }

    #[test]
    fn lifecycle_is_strict_and_does_not_count_as_sql() {
        let query = "query I\nselect 1\n----\n1";
        let load = "load {TEST_DIR}/x.db";
        for bad in [
            "load /tmp/x.db",
            "load x.db",
            "load :memory:",
            "load {TEST_DIR}/.db",
            "load {TEST_DIR}/../x.db",
            "load {TEST_DIR}/a/b.db",
            r"load {TEST_DIR}/a\b.db",
            "load {TEST_DIR}/x.db readonly",
            "load {TEST_DIR}/x.db readwrite v1.5.0",
            "load {TEST_DIR}/x.db\nextra",
            "restart extra",
            "restart\nextra",
        ] {
            assert_ne!(
                run(&format!("{load}\n\n{bad}\n\n{query}")).2,
                "PASS",
                "{bad}"
            );
        }
        assert_ne!(run(&format!("restart\n\n{query}")).2, "PASS");
        assert_ne!(run(&format!("{load}\n\nrestart")).2, "PASS");
        for directive in [load, "restart"] {
            for body in [
                format!("loop i 0 1\n\n{directive}\n\nendloop"),
                format!("concurrentloop i 0 1\n\n{directive}\n\n{query}\n\nendloop"),
            ] {
                assert_ne!(run(&format!("{load}\n\n{body}\n\n{query}")).2, "PASS");
            }
        }
    }
    #[test]
    fn transactions_overlap_on_separate_connections() {
        use std::{
            sync::{Mutex, mpsc},
            time::Duration,
        };
        let mut db = Session::default();
        db.execute_one("create table t(i int)").unwrap();
        let frame = Loop::new(0, &["concurrentloop", "id", "0", "2"]).unwrap();
        let (tx0, rx0) = mpsc::channel();
        let (tx1, rx1) = mpsc::channel();
        let receivers = [Mutex::new(rx0), Mutex::new(rx1)];
        let senders = [tx0, tx1];
        concurrent(&db, frame, &[], |mut session, bindings| {
            session.execute_one("begin").unwrap();
            session.execute_one("insert into t values (1)").unwrap();
            let id = bindings[0].value.parse::<usize>().unwrap();
            senders[1 - id].send(()).unwrap();
            receivers[id]
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            let rows = session.execute_one("select i from t").unwrap();
            assert_eq!(rows.rows.len(), 1);
            session.execute_one("commit").unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(db.execute_one("select i from t").unwrap().rows.len(), 2);
    }

    #[test]
    fn concurrent_workers_inherit_bindings_but_not_transactions() {
        let input = "statement ok
create table t(i int)

statement ok
begin

statement ok
insert into t values (99)

foreach x 10 20

concurrentloop id 1 3
# Each connection sees only committed rows.
query I rowsort
select i from t where i = 99
----

statement ok
begin

loop j 0 2

statement ok
insert into t values ({x} + ${id} + {j})

endloop

statement ok
commit

endloop

endloop

statement ok
rollback

query II
select count(*), sum(i) from t
----
8\t136";
        assert_eq!(run(input).2, "PASS");
    }

    #[test]
    fn concurrent_failures_keep_the_physical_record_and_bindings() {
        let input = "concurrentloop i 1 4\n\nloop j 1 2\n\nquery I\nselect {i}\n----\n1\n\nendloop\n\nendloop";
        let (prefix, total, error) = run(input);
        assert_eq!((prefix, total), (2, 5));
        assert!(
            error.starts_with("record 3: i=2: j=1: row 1 column 1"),
            "{error}"
        );
    }

    #[test]
    fn concurrent_loops_fail_closed() {
        for body in [
            "",
            "require skip_reload",
            "statement ok con\nselect 1",
            "query I con\nselect 1\n----\n1",
            "statement error\nbad sql",
            "onlyif i=0\nstatement ok\nselect 1",
            "concurrentloop k 1 3\n\nstatement ok\nselect 1\n\nendloop",
            "loop k 1 3\n\nstatement ok\nselect 1",
        ] {
            let input = format!("concurrentloop i 0 2\n\n{body}\n\nendloop");
            assert_ne!(run(&input).2, "PASS", "{body}");
        }
        assert_ne!(
            run("concurrentloop i 0 65\n\nstatement ok\nselect 1\n\nendloop").2,
            "PASS"
        );
    }

    #[test]
    fn foreach_accepts_comparison_operators_and_literal_braces() {
        let input = "foreach op < <= <>\n\nquery I\nselect 1 {op} 2\n----\n1\n\nendloop";
        assert_eq!(run(input).2, "PASS");
        let input = "foreach v '{abc}'\n\nquery T\nselect {v}\n----\n{abc}\n\nendloop";
        assert_eq!(run(input).2, "PASS");
        assert!(tokens(&["'{DATA_DIR}'"]).is_err());
    }

    #[test]
    fn comments_can_separate_loop_directives_from_records() {
        let input = "loop i 0 1\n# nested\nforeach n 2\n# check\nquery I\nselect {i}+{n}\n----\n2\n\nendloop\n# outer\nendloop\n# after\nquery I\nselect 3\n----\n3";
        assert_eq!(run(input), (6, 6, "PASS".into()));
        assert_ne!(run(&input.replace("select 3", "select 4")).2, "PASS");
    }

    #[test]
    fn nested_loops_share_the_session_and_preserve_order() {
        let input = "statement ok
create table t (n int)

loop i 1 3
# Two iterations

foreach x,y 1,2 3,4

statement ok
insert into t values ({i} * 100 + ${x} * 10 + {y})

endloop

endloop

query I
select n from t
----
112
134
212
234";
        assert_eq!(run(input), (7, 7, "PASS".into()));
    }

    #[test]
    fn checks_each_iteration_without_rewriting_expected_values() {
        let input = "foreach n 1 2\n\nquery I\nselect {n}\n----\n1\n\nendloop";
        let (prefix, total, error) = run(input);
        assert_eq!((prefix, total), (1, 3));
        assert!(error.contains("record 2: n=2: row 1 column 1"), "{error}");
        assert_ne!(
            run("foreach n a\n\nquery T\nselect '{n}'\n----\n{n}\n\nendloop").2,
            "PASS"
        );
        assert_eq!(tokens(&["<NUMERIC>"]).unwrap().len(), 12);
        let input = "foreach t <numeric>\n\nquery T\nselect '{t}'\n----\ntinyint\n\nendloop";
        assert!(run(input).2.contains("t=smallint: row 1"));
    }

    #[test]
    fn rejects_malformed_or_unsupported_loops() {
        let query = "query I\nselect 1\n----\n1";
        for header in [
            "loop i 0 0",
            "loop i 2 1",
            "loop i -1 2",
            "loop i 1 bad",
            "loop i 0 1 extra",
            "foreach n",
            "foreach x,y 1,2 3",
            "foreach x,y 1,2,3",
            "foreach n <variable:x>",
            "foreach n <compression>",
            "foreach n a !a",
            "concurrentloop i 0 0",
            "loop i 0 1\nrequire xyz",
        ] {
            assert_ne!(
                run(&format!("{header}\n\n{query}\n\nendloop")).2,
                "PASS",
                "{header}"
            );
        }
        for body in [
            "",
            "require xyz",
            "skipif duckdb",
            "load",
            "continue",
            "halt",
        ] {
            assert_ne!(
                run(&format!("loop i 0 1\n\n{body}\n\nendloop\n\n{query}")).2,
                "PASS"
            );
        }
        assert_ne!(run(&format!("loop i 0 1\n\n{query}")).2, "PASS");
        assert_ne!(run(&format!("{query}\n\nendloop")).2, "PASS");
    }

    #[test]
    fn requirements_preserve_the_session_and_check_all_sql() {
        let input = "require noforcestorage\n\nstatement ok\ncreate table t(i int)\n\n\
                     require skip_reload\n# keep the table\nstatement ok\ninsert into t values (7)\n\n\
                     require no_force_storage\n\nquery I\nselect i from t\n----\n7";
        assert_eq!(run(input), (6, 6, "PASS".into()));
        assert!(
            run(&input.replace("----\n7", "----\n8"))
                .2
                .contains("record 6: row 1")
        );
    }

    #[test]
    fn checks_the_worker_target() {
        for (name, present) in [
            ("64bit", size_of::<usize>() == 8),
            ("linux", env::consts::OS == "linux"),
            ("windows", env::consts::OS == "windows"),
            ("NOTWINDOWS", env::consts::OS != "windows"),
        ] {
            let input = format!("require {name}\n\nquery I\nselect 1\n----\n1");
            let (passed, _, status) = run(&input);
            assert_eq!(status == "PASS", present, "{name}");
            assert_eq!(passed, if present { 2 } else { 0 });
        }
    }

    #[test]
    fn requirements_cannot_replace_sql_or_hide_other_directives() {
        let query = "query I\nselect 1\n----\n1";
        assert_ne!(run("require skip_reload").2, "PASS");
        for bad in [
            "require",
            "require skip_reload extra",
            "require skip_reload\nstatement ok\ninvalid",
            "require skip_reload\n# comment\nskipif duckdb",
            "require parquet",
            "require vector_size 2048",
            "require ram 16gb",
            "require skip_reload\n\nrestart",
            "loop i 0 1\n\nrequire skip_reload\n\nendloop",
        ] {
            assert_ne!(run(&format!("{query}\n\n{bad}")).2, "PASS", "{bad}");
        }
    }

    #[test]
    fn exact_decimal_and_flat_row_checks() {
        assert_eq!(run("query II\nselect 1.20,2.00\n----\n1.2\n2").2, "PASS");
        for expected in ["1.2", "1.2\n2\n3", "1.200000000000000001\n2", "2\n1.2"] {
            assert_ne!(
                run(&format!("query II\nselect 1.20,2.00\n----\n{expected}")).2,
                "PASS"
            );
        }
        let pattern = "<REGEX>:Conversion Error.*Casting value.*is out of range.*";
        for (sql, pass) in [
            ("9.99::decimal(2,1)", true),
            ("'9.99'::decimal(2,1)", false),
            ("1::decimal(0)", false),
            ("1::unsupported", false),
        ] {
            assert_eq!(
                run(&format!("statement error\nselect {sql}\n----\n{pattern}")).2 == "PASS",
                pass
            );
        }
    }

    #[test]
    fn checks_order_and_values() {
        assert_eq!(run("query I rowsort\nvalues (2),(1)\n----\n1\n2").2, "PASS");
        assert_eq!(
            run("query III\nselect 1/2, true, null\n----\n0.50\t1\tNULL").2,
            "PASS"
        );
        assert_eq!(
            run("statement error\nselect 'bad'::int\n----\ninvalid numeric cast").2,
            "PASS"
        );
    }
    #[test]
    fn numeric_errors_require_the_right_runtime_diagnostic() {
        for (sql, wanted) in [
            (
                "select factorial(-4)",
                "factorial of a negative number is undefined",
            ),
            ("select 34!", "<REGEX>:.*Out of Range Error.*out of range.*"),
            ("select binom(140,70)", "Value out of range"),
            (
                "select binom(4,-2)",
                "binom with negative input is undefined",
            ),
            (
                "select lcm(9223372036854775807,2)",
                "lcm value is out of range",
            ),
            ("select 128::tinyint", "Conversion Error"),
            ("select '255.5'::utinyint", "Conversion Error"),
            (
                "select 256::bigint::utinyint",
                "Conversion Error: Type INT64 with value 256 can't be cast because the value is out of range for the destination type UINT8",
            ),
            (
                "select 255::utinyint + 1",
                "Out of Range Error: Overflow in addition of UINT8 (255 + 1)!",
            ),
            (
                "select 'hello'::int",
                "<REGEX>:.*Conversion Error.*Could not convert string.*",
            ),
            (
                "select gcd(-9223372036854775808,0)",
                "Overflow on abs(-9223372036854775808)",
            ),
            (
                "select sum(i) from (values (170141183460469231731687303715884105727),(1)) t(i)",
                "Overflow in HUGEINT addition",
            ),
            (
                "select 127::tinyint + 1",
                "Out of Range Error: Overflow in addition of INT8 (127 + 1)!",
            ),
            ("select 1//0", "<REGEX>:.*Division by zero.*"),
            (
                "select (-32768)::smallint // -1",
                "<REGEX>:Out of Range Error.*Overflow in division.*",
            ),
        ] {
            let input =
                format!("statement error\n{sql}\n----\n{wanted}\n\nquery I\nselect 42\n----\n42");
            assert_eq!(run(&input).2, "PASS", "{input}");
        }
    }

    #[test]
    fn insert_target_binds_before_numeric_source() {
        for target in ["missing", "t(unknown)", "t(i,i)"] {
            let input = format!(
                "statement ok\ncreate table t(i int)\n\nstatement error\ninsert into {target} values (35!)\n----\nValue out of range"
            );
            assert_ne!(run(&input).2, "PASS", "{target}");
        }
    }

    #[test]
    fn unrelated_failures_and_weak_patterns_never_count() {
        for (sql, wanted) in [
            ("select factorial(-3)", "Value out of range"),
            ("select factorial(-3)", "factorial"),
            ("select factorial(-3)", "<REGEX>:.*"),
            ("select factorial(-3)", "<REGEX>:.*Error.*"),
            (
                "select factorial(-3)",
                "<REGEX>:.*Out of Range Error.*out of range.*",
            ),
            ("select 35!", "<REGEX>:.*Out of Range Error.*[.*"),
            ("select 35!", "Value out of range\nignored"),
            ("select 35!", ""),
            (
                "select 170141183460469231731687303715884105727 + 1",
                "Overflow in HUGEINT addition",
            ),
            (
                "select sum(170141183460469231731687303715884105727) from range(2)",
                "Overflow in HUGEINT addition",
            ),
            ("select '0xFF'::int", "Conversion Error"),
            ("select '0xFF'::utinyint", "Conversion Error"),
            ("select '1_0'::uhugeint", "Conversion Error"),
            (
                "select 255::utinyint + 1",
                "Out of Range Error: Overflow in addition of INT8 (255 + 1)!",
            ),
            ("select '1_000'::int", "Conversion Error"),
            ("select '1e-9999999999'::int", "Conversion Error"),
            ("select 'true'::boolean", "Conversion Error"),
            ("select '1e100'::float", "Conversion Error"),
            ("select 35!; select 2", "Value out of range"),
            ("select 35!; unsupported", "Value out of range"),
            ("select factorial(3.5)", "invalid argument to Factorial"),
            (
                "select missing(42)",
                "<REGEX>:.*Out of Range Error.*out of range.*",
            ),
            (
                "select 127::tinyint + 1",
                "<REGEX>:Out of Range Error.*Overflow in division.*",
            ),
            (
                "select 127::tinyint + 1",
                "Out of Range Error: Overflow in addition of INT8 (127 + 2)!",
            ),
            ("select 127::tinyint + 1", "Conversion Error"),
            ("select 1//0", "Out of Range Error"),
            ("select null", "Value out of range"),
        ] {
            let input = format!("statement error\n{sql}\n----\n{wanted}");
            assert_ne!(run(&input).2, "PASS", "{input}");
        }
        assert!(!verified_error(
            &Error::Other("Value out of range".into()),
            "Value out of range"
        ));
    }

    #[test]
    fn names_select_independent_transactions_across_records() {
        let input = "statement ok
create table t(i int)

statement ok writer
begin

statement ok writer
insert into t values (7)

query I reader
select count(*) from t
----
0

query I writer
select i from t
----
7

statement ok writer
commit

query I rowsort
select i from t
----
7

statement error reader
select 'bad'::int
----
invalid numeric cast";
        assert_eq!(run(input).2, "PASS");
        assert_ne!(
            run(&input.replace("query I writer", "query I reader")).2,
            "PASS"
        );
    }

    #[test]
    fn rejects_incomplete_or_incorrect_files() {
        for bad in [
            "",
            "# only",
            "query I valuesort\nselect 1\n----\n1",
            "query I rowsort label\nselect 1\n----\n1",
            "require skip_reload",
            "statement ok con1 extra\nselect 1",
            "statement error con1\nunsupported",
            "query I con1\nselect 2; select 1\n----\n1",
            "query I\nvalues (2),(1)\n----\n1\n2",
            "query I\nselect 1/2\n----\n0.6",
            "statement error\nselect 'bad'::int; unsupported\n----\ninvalid numeric cast",
            "statement error\nselect 'bad'::int\n----\ninteger overflow",
            "query I\nselect 1\n----\n1\n\nskipif duckdb",
            "query I\nselect 2; select 1\n----\n1",
            "require xyz",
            "query II\nselect 1\n----\n1",
            "query I\nselect 1\n----\n2",
            "statement error\nunsupported",
            "query I\nselect 1\n----\n1\n\nhalt",
            "query I\nselect 1\n----\n1\n2",
        ] {
            assert_ne!(run(bad).2, "PASS", "{bad}")
        }
    }
}

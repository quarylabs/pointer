//! Run each file in a fresh, resource-limited copy of this executable.
use pointer::{Error, Output, Session, Value};
use std::{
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
    if matches!(error, Error::NoMatchingFunction | Error::InvalidCodepoint) {
        let message = error.to_string();
        let Some(pattern) = expected.strip_prefix("<REGEX>:") else {
            return expected == message;
        };
        let Some(prefix) = pattern
            .strip_prefix('^')
            .or_else(|| pattern.strip_prefix(".*"))
            .and_then(|s| s.strip_suffix(".*"))
        else {
            return false;
        };
        return prefix
            .split_once(": ")
            .is_some_and(|(_, detail)| literal(detail) && detail.split_whitespace().count() >= 2)
            && message
                .strip_prefix(prefix)
                .is_some_and(|s| s.is_empty() || s.starts_with(' '));
    }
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
        || !matches!(order, [] | ["nosort"] | ["rowsort"])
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
    if order == ["rowsort"] {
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

fn record(db: &mut Session, lines: &[&str]) -> Result<(), String> {
    let header: Vec<_> = lines[0].split_whitespace().collect();
    let (sql, expected) = match lines.iter().position(|s| *s == "----") {
        Some(i) => (&lines[1..i], Some(&lines[i + 1..])),
        None => (&lines[1..], None),
    };
    let sql = sql.join("\n");
    match header.as_slice() {
        ["query", ..] => compare(
            &header,
            db.execute_one(&sql)?,
            expected.ok_or("missing ----")?,
        ),
        ["statement", "ok"] if expected.is_none() => db.execute_one(&sql).map(|_| ()),
        ["statement", "error"] => {
            // Only accept explicitly checked errors, never parse/feature failures.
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

fn run(input: &str) -> (usize, usize, String) {
    let lines: Vec<_> = input.lines().collect();
    let records: Vec<_> = lines
        .split(|s| s.trim().is_empty())
        .filter_map(|block| {
            let start = block
                .iter()
                .position(|s| !s.trim_start().starts_with('#'))?;
            Some(&block[start..])
        })
        .collect();
    let mut db = Session::default();
    if records.is_empty() {
        return (0, 0, "empty".into());
    }
    for (i, lines) in records.iter().enumerate() {
        if let Err(e) = record(&mut db, lines) {
            return (i, records.len(), format!("record {}: {e}", i + 1));
        }
    }
    (records.len(), records.len(), "PASS".into())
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
    fn string_diagnostics_require_a_typed_error_and_literal_prefix() {
        let expected = "<REGEX>:^Binder Error: No function matches.*";
        assert!(verified_error(&Error::NoMatchingFunction, expected));
        assert!(!verified_error(
            &Error::Other(Error::NoMatchingFunction.to_string()),
            expected
        ));
        assert!(!verified_error(&Error::InvalidCodepoint, expected));
        for pattern in [
            "",
            "<REGEX>:.*Binder Error: .*",
            "<REGEX>:^Binder Error: No fu.*",
            "<REGEX>:^Binder Error: No .*matches.*",
        ] {
            assert!(!verified_error(&Error::NoMatchingFunction, pattern));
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
                "select sum(170141183460469231731687303715884105727) from range(2)",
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
    fn rejects_incomplete_or_incorrect_files() {
        for bad in [
            "",
            "# only",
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

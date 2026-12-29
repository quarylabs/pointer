use super::{Date, Expr, Result, SECOND, Timestamp, Value, civil, days};
use crate::ListFn;

#[derive(Clone)]
pub(crate) struct Formats {
    patterns: Vec<Vec<Item>>,
    format_sql: String,
    tolerant: bool,
}

impl Formats {
    pub(super) fn new(format: Expr, tolerant: bool) -> Result<Self> {
        let patterns = match &format {
            Expr::Literal(Value::Null) => Vec::new(),
            Expr::ListCall(ListFn::Pack, items, _) => {
                if items.is_empty() {
                    return Err("strptime requires at least one format".into());
                }
                items.iter().map(compile).collect::<Result<_>>()?
            }
            other => vec![compile(other)?],
        };
        Ok(Self {
            patterns,
            format_sql: format.default_sql()?,
            tolerant,
        })
    }

    pub(crate) fn default_sql(&self, input: &Expr) -> Result<String> {
        let name = if self.tolerant {
            "try_strptime"
        } else {
            "strptime"
        };
        Ok(format!(
            "{name}({}, {})",
            input.default_sql()?,
            self.format_sql
        ))
    }

    pub(crate) fn eval(&self, input: Value) -> Result<Value> {
        let text = match input {
            Value::Null => return Ok(Value::Null),
            Value::Text(text) => text,
            _ => return Err("strptime expects VARCHAR input".into()),
        };
        if self.patterns.is_empty() {
            return Ok(Value::Null);
        }
        let trimmed = text.trim_ascii();
        let special = ["epoch", "infinity", "-infinity"].into_iter().find(|s| {
            trimmed
                .get(..s.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(s))
        });
        let parsed = match special {
            Some(s) if s.len() == trimmed.len() => {
                return Timestamp::parse(s).map(Value::Timestamp);
            }
            Some(_) => None,
            None => self.patterns.iter().find_map(|p| parse(&text, p)),
        };
        match parsed {
            Some(ts) => Ok(Value::Timestamp(ts)),
            None if self.tolerant => Ok(Value::Null),
            None => Err("Could not parse string according to strptime format".into()),
        }
    }
}

#[derive(Clone, Copy)]
enum Item {
    Literal(char),
    Space,
    Field(char),
}

fn compile(expr: &Expr) -> Result<Vec<Item>> {
    let Expr::Literal(Value::Text(pattern)) = expr else {
        return Err("strptime requires a constant VARCHAR format or list of formats".into());
    };
    if pattern.is_empty() {
        return Err("empty strptime format".into());
    }
    let mut items = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c.is_ascii_whitespace() {
            if !matches!(items.last(), Some(Item::Space)) {
                items.push(Item::Space);
            }
        } else if c != '%' {
            items.push(Item::Literal(c));
        } else {
            let spec = chars.next().ok_or("incomplete strptime directive")?;
            match spec {
                '%' => items.push(Item::Literal('%')),
                '-' => {
                    let field = chars
                        .next()
                        .filter(|c| "dmyHIMSj".contains(*c))
                        .ok_or("invalid unpadded strptime directive")?;
                    items.push(Item::Field(field));
                }
                'c' | 'x' | 'X' | 'T' => {
                    use Item::{Field as F, Literal as L};
                    if matches!(spec, 'c' | 'x') {
                        items.extend([F('Y'), L('-'), F('m'), L('-'), F('d')]);
                    }
                    if spec == 'c' {
                        items.push(Item::Space);
                    }
                    if spec != 'x' {
                        items.extend([F('H'), L(':'), F('M'), L(':'), F('S')]);
                    }
                }
                c if "aAwudhbBmyYGHIpMSfgjUWV".contains(c) => items.push(Item::Field(c)),
                _ => return Err(format!("unsupported strptime directive %{spec}").into()),
            }
        }
    }
    Ok(items)
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

fn name(input: &mut &str, choices: &[&str], short: bool) -> Option<i64> {
    for (index, word) in choices.iter().enumerate() {
        let word = if short { &word[..3] } else { word };
        if input
            .get(..word.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(word))
        {
            *input = &input[word.len()..];
            return Some(index as i64);
        }
    }
    None
}

fn number(input: &mut &str, field: char) -> Option<i64> {
    let width = match field {
        'w' | 'u' => 1,
        'j' | 'g' => 3,
        'Y' | 'G' => 4,
        'f' => 6,
        _ => 2,
    };
    let digits = input
        .bytes()
        .take(width)
        .take_while(u8::is_ascii_digit)
        .count();
    let n = input[..digits].parse::<i64>().ok()?;
    *input = &input[digits..];
    Some(if matches!(field, 'f' | 'g') {
        n * 10_i64.pow(6 - digits as u32)
    } else {
        n
    })
}

enum Offset {
    Calendar,
    Ordinal(i64),
    Week { first: i64, week: i64 },
    Iso,
}

#[derive(Default)]
struct CalendarFields {
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    weekday: Option<i64>,
    iso_year: Option<i64>,
    iso_week: Option<i64>,
    iso_day: Option<i64>,
    offset: Option<Offset>,
}

impl CalendarFields {
    fn set(&mut self, field: char, n: i64) -> Option<()> {
        use Offset::*;
        match field {
            'Y' | 'y' => {
                self.year = Some(if field == 'Y' {
                    n
                } else if n >= 69 {
                    1900 + n
                } else {
                    2000 + n
                });
                if matches!(self.offset, Some(Iso)) {
                    self.offset = None;
                }
            }
            'm' if (1..=12).contains(&n) => {
                self.month = Some(n);
                self.offset = Some(Calendar);
            }
            'd' if (1..=31).contains(&n) => {
                self.day = Some(n);
                self.offset = Some(Calendar);
            }
            'w' if n <= 6 => self.weekday = Some(n),
            'u' if (1..=7).contains(&n) && self.iso_day.is_none() => self.iso_day = Some(n),
            'G' | 'V' => {
                if field == 'G' && self.iso_year.is_none() {
                    self.iso_year = Some(n);
                } else if field == 'V' && (1..=53).contains(&n) && self.iso_week.is_none() {
                    self.iso_week = Some(n);
                } else {
                    return None;
                }
                match self.offset {
                    Some(Calendar) => (),
                    None if self.year.is_some() && field == 'G' => (),
                    None if self.year.is_some() => return None,
                    None | Some(Iso) => self.offset = Some(Iso),
                    _ => return None,
                }
            }
            'j' | 'U' | 'W' => {
                let offset = match field {
                    'j' if (1..=366).contains(&n) => Ordinal(n),
                    'U' | 'W' if n <= 53 => Week {
                        first: i64::from(field == 'W'),
                        week: n,
                    },
                    _ => return None,
                };
                match self.offset {
                    Some(Calendar) => (),
                    None => self.offset = Some(offset),
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(())
    }

    fn date(self) -> Option<Date> {
        let y = self.year.unwrap_or(1900);
        let day = match self.offset {
            None | Some(Offset::Calendar) => {
                return Date::new(y, self.month.unwrap_or(1), self.day.unwrap_or(1));
            }
            Some(Offset::Ordinal(n)) => {
                let day = days(y, 1, 1) + n - 1;
                if day >= days(y + 1, 1, 1) {
                    return None;
                }
                day
            }
            Some(Offset::Week { first, week }) => {
                // Week one starts on the first Sunday (%U) or Monday (%W).
                let jan1 = days(y, 1, 1);
                let week1 = jan1 + (first - jan1 - 4).rem_euclid(7);
                week1 + 7 * (week - 1) + (self.weekday.unwrap_or(first) - first).rem_euclid(7)
            }
            Some(Offset::Iso) => {
                let jan4 = days(self.iso_year.unwrap_or(1900), 1, 4);
                let monday = jan4 - (jan4 + 3).rem_euclid(7);
                monday + 7 * (self.iso_week.unwrap_or(1) - 1) + self.iso_day.unwrap_or(1) - 1
            }
        };
        let (y, m, d) = civil(day);
        Date::new(y, m, d)
    }
}

fn parse(mut input: &str, pattern: &[Item]) -> Option<Timestamp> {
    input = input.trim_ascii_start();
    let mut date = CalendarFields::default();
    let (mut hour, mut minute, mut second, mut micros) = (0, 0, 0, 0);
    let mut meridiem = None;
    for &item in pattern {
        match item {
            Item::Literal(c) => input = input.strip_prefix(c)?,
            Item::Space => {
                let rest = input.trim_ascii_start();
                if rest.len() == input.len() {
                    return None;
                }
                input = rest;
            }
            Item::Field(c @ ('a' | 'A')) => {
                name(&mut input, &WEEKDAYS, c == 'a')?;
            }
            Item::Field(c @ ('h' | 'b' | 'B')) => {
                // Unlike numeric %m, a name does not override an ordinal or week date.
                date.month = Some(name(&mut input, &MONTHS, c != 'B')? + 1);
            }
            Item::Field('p') => meridiem = Some(name(&mut input, &["AM", "PM"], false)?),
            Item::Field(c) => {
                let n = number(&mut input, c)?;
                match c {
                    'H' if n < 24 => hour = n,
                    'I' if (1..=12).contains(&n) => hour = n,
                    'M' if n < 60 => minute = n,
                    'S' if n < 60 => second = n,
                    'g' | 'f' => micros = n,
                    'H' | 'I' | 'M' | 'S' => return None,
                    _ => date.set(c, n)?,
                }
            }
        }
    }
    if !input.trim_ascii().is_empty() {
        return None;
    }
    if let Some(pm) = meridiem {
        if hour > 12 {
            return None;
        }
        hour = hour % 12 + 12 * pm;
    }
    let clock = ((hour * 60 + minute) * 60 + second) * SECOND + micros;
    Timestamp::new(date.date()?, clock).ok()
}

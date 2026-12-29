use super::{Error, Expr, Parser, Result, Token, Type, Value};
use std::fmt;

/// Signed days since 1970-01-01. DuckDB reserves ±INT_MAX, not INT_MIN.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Date(i32);

const FORMAT: Error = Error::Conversion("invalid date field format");
const RANGE: Error = Error::Conversion("date field value out of range");

// March-based 400-year cycles (Howard Hinnant's civil calendar algorithms).
// Keep intermediate days wide so January and ISO week calculations work
// even in years that straddle the storage limits.
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let m = (m + 9) % 12;
    365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + d
        - 719469
}

fn civil(day: i64) -> (i64, i64, i64) {
    let z = day + 719468;
    let n = z.rem_euclid(146097);
    let year = (n - n / 1460 + n / 36524 - n / 146096) / 365;
    let ordinal = n - (365 * year + year / 4 - year / 100);
    let month = (5 * ordinal + 2) / 153;
    let day = ordinal - (153 * month + 2) / 5 + 1;
    let y = z.div_euclid(146097) * 400 + year + i64::from(month >= 10);
    (y, (month + 2) % 12 + 1, day)
}

impl Date {
    fn finite(self) -> bool {
        self.0.unsigned_abs() != i32::MAX as u32
    }

    fn new(y: i64, m: i64, d: i64) -> Option<Self> {
        if !(-5877641..=5881580).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
            return None;
        }
        let n = days(y, m, d);
        let date = Self(i32::try_from(n).ok()?);
        (date.finite() && civil(n) == (y, m, d)).then_some(date)
    }

    pub(crate) fn parse(s: &str) -> Result<Self> {
        let s = s.trim_ascii();
        let (neg, s) = s.strip_prefix('-').map_or((false, s), |s| (true, s));
        if s.eq_ignore_ascii_case("epoch") {
            return Ok(Self(0));
        }
        if s.eq_ignore_ascii_case("inf") || s.eq_ignore_ascii_case("infinity") {
            return Ok(Self(if neg { -i32::MAX } else { i32::MAX }));
        }
        let sep = s.find(['-', '/', '\\', ' ']).ok_or(FORMAT)?;
        let (year, rest) = s.split_at(sep);
        let (month, day) = rest[1..].split_once(&rest[..1]).ok_or(FORMAT)?;
        let (day, suffix) = day.split_at(day.bytes().take_while(u8::is_ascii_digit).count());
        let bc = suffix
            .get(..5)
            .is_some_and(|s| s.eq_ignore_ascii_case(" (bc)"));
        let suffix = if bc { &suffix[5..] } else { suffix };
        if !suffix.is_empty() {
            let time = suffix
                .strip_prefix([' ', 'T'])
                .ok_or(FORMAT)?
                .trim_ascii_start();
            validate_time(time)?;
        }
        if year.is_empty()
            || month.len() > 2
            || day.len() > 2
            || ![year, month, day]
                .iter()
                .all(|v| v.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(FORMAT);
        }
        let y = year.parse::<i64>().map_err(|_| RANGE)?;
        if bc && (neg || y == 0) {
            return Err(FORMAT);
        }
        let y = if bc {
            1 - y
        } else if neg {
            -y
        } else {
            y
        };
        Self::new(
            y,
            month.parse().map_err(|_| FORMAT)?,
            day.parse().map_err(|_| FORMAT)?,
        )
        .ok_or(RANGE)
    }

    pub(crate) fn result_type(l: Type, op: &Token, r: Type) -> Result<Type> {
        use Type::*;
        match (l, op, r) {
            (Date | Null, Token::Minus, Date) => Ok(BigInt),
            (
                Date,
                Token::Plus | Token::Minus,
                Int | SmallInt | TinyInt | UTinyInt | USmallInt | Null,
            )
            | (Int | SmallInt | TinyInt | UTinyInt | USmallInt | Null, Token::Plus, Date) => {
                Ok(Date)
            }
            _ => Err("unsupported DATE arithmetic".into()),
        }
    }

    pub(crate) fn binary(l: &Value, op: &Token, r: &Value) -> Result<Value> {
        Self::result_type(l.ty(), op, r.ty())?;
        let (date, offset) = match (l, r) {
            (Value::Date(a), Value::Date(b)) => {
                return Ok(Value::BigInt(i64::from(a.0) - i64::from(b.0)));
            }
            (Value::Date(d), n) | (n, Value::Date(d)) => {
                (*d, n.integer().ok_or("expected day count")? as i64)
            }
            _ => unreachable!(),
        };
        if !date.finite() {
            return Ok(Value::Date(date));
        }
        // INT_MIN round-trips as a date, but is outside the arithmetic range.
        if date.0 == i32::MIN {
            return Err(Error::Range("Date out of range"));
        }
        let n = i64::from(date.0) + if *op == Token::Minus { -offset } else { offset };
        i32::try_from(n)
            .ok()
            .map(Self)
            .filter(|d| d.finite() && d.0 != i32::MIN)
            .map(Value::Date)
            .ok_or(Error::Range("Date out of range"))
    }
}

fn valid_offset(zone: &str) -> bool {
    let Some(body) = zone.strip_prefix(['+', '-']) else {
        return false;
    };
    if !body.is_ascii() {
        return false;
    }
    let mut fields = body.split(':');
    let first = fields.next().unwrap();
    let valid = |s: &str, max: u8| {
        s.len() == 2
            && s.bytes().all(|c| c.is_ascii_digit())
            && s.parse::<u8>().is_ok_and(|v| v < max)
    };
    if body.len() == 4 && !body.contains(':') {
        return valid(&body[..2], 24) && valid(&body[2..], 60);
    }
    valid(first, 24) && fields.clone().count() <= 2 && fields.all(|s| valid(s, 60))
}

// A DATE cast validates the clock but retains the original calendar day,
// even at 24:00:00. Do not treat unsupported zones as conversion faults.
fn validate_time(time: &str) -> Result<()> {
    let (time, zone) = time.split_at(time.find(['+', '-', 'Z']).unwrap_or(time.len()));
    let time = if zone == "Z" {
        time.strip_suffix(' ').unwrap_or(time)
    } else {
        time
    };
    let field = |s: &str, width: usize| {
        if s.is_empty() || s.len() > width || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(FORMAT);
        }
        s.parse::<u8>().map_err(|_| FORMAT)
    };
    let (hour, rest) = time.split_once(':').ok_or(FORMAT)?;
    let (minute, second) = rest.split_once(':').unwrap_or((rest, "00"));
    // DuckDB allows a trailing colon, but not an empty interior field.
    let minute = if rest.is_empty() { "0" } else { minute };
    let second = if second.is_empty() { "0" } else { second };
    let (second, fraction) = match second.split_once('.') {
        Some((s, f)) if f.bytes().all(|b| b.is_ascii_digit()) => (s, f),
        Some(_) => return Err(FORMAT),
        None => (second, ""),
    };
    let (h, m, s) = (field(hour, 10)?, field(minute, 2)?, field(second, 2)?);
    if h > 24
        || m >= 60
        || s >= 60
        || (h == 24 && (m != 0 || s != 0 || fraction.contains(|c| c != '0')))
    {
        return Err(FORMAT);
    }
    if !zone.is_empty() && zone != "Z" {
        if valid_offset(zone) {
            return Err("unsupported DATE time zone".into());
        }
        return Err(FORMAT);
    }
    Ok(())
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.finite() {
            return f.write_str(if self.0 < 0 { "-infinity" } else { "infinity" });
        }
        let (y, m, d) = civil(self.0.into());
        if y <= 0 {
            write!(f, "{:04}-{m:02}-{d:02} (BC)", 1 - y)
        } else {
            write!(f, "{y:04}-{m:02}-{d:02}")
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Calendar {
    Make,
    Finite,
    Infinite,
    LastDay,
    Part(Part),
    Diff(Part),
}

#[derive(Clone, Copy)]
pub(super) enum Part {
    Year,
    Quarter,
    Month,
    Day,
    Dow,
    IsoDow,
    Doy,
    Week,
    IsoYear,
    YearWeek,
    Era,
    Decade,
    Century,
    Millennium,
    Hour,
    Minute,
    Second,
    Millisecond,
    Microsecond,
    Epoch,
    Julian,
}

impl Part {
    pub(super) fn sql_name(self) -> &'static str {
        match self {
            Self::Year => "year",
            Self::Quarter => "quarter",
            Self::Month => "month",
            Self::Day => "day",
            Self::Dow => "dow",
            Self::IsoDow => "isodow",
            Self::Doy => "doy",
            Self::Week => "week",
            Self::IsoYear => "isoyear",
            Self::YearWeek => "yearweek",
            Self::Era => "era",
            Self::Decade => "decade",
            Self::Century => "century",
            Self::Millennium => "millennium",
            Self::Hour => "hour",
            Self::Minute => "minute",
            Self::Second => "second",
            Self::Millisecond => "millisecond",
            Self::Microsecond => "microsecond",
            Self::Epoch => "epoch",
            Self::Julian => "julian",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        use Part::*;
        Some(match name {
            "year" => Year,
            "quarter" => Quarter,
            "month" => Month,
            "day" | "dayofmonth" => Day,
            "dow" | "weekday" | "dayofweek" => Dow,
            "isodow" => IsoDow,
            "doy" | "dayofyear" => Doy,
            "week" | "weekofyear" => Week,
            "isoyear" => IsoYear,
            "yearweek" => YearWeek,
            "era" => Era,
            "decade" => Decade,
            "century" => Century,
            "millennium" => Millennium,
            "hour" => Hour,
            "minute" => Minute,
            "second" => Second,
            "millisecond" | "milliseconds" => Millisecond,
            "microsecond" | "microseconds" => Microsecond,
            "epoch" => Epoch,
            "julian" => Julian,
            _ => return None,
        })
    }

    fn extract(self, date: Date) -> Value {
        use Part::*;
        let n = i64::from(date.0);
        let (y, m, d) = civil(n);
        let weekday = (n + 3).rem_euclid(7) + 1;
        let period = |size: i64| {
            if y > 0 {
                (y - 1) / size + 1
            } else {
                y / size - 1
            }
        };
        Value::BigInt(match self {
            Year => y,
            Quarter => (m - 1) / 3 + 1,
            Month => m,
            Day => d,
            Dow => weekday % 7,
            IsoDow => weekday,
            Doy => n - days(y, 1, 1) + 1,
            Era => i64::from(y > 0),
            Decade => y / 10,
            Century => period(100),
            Millennium => period(1000),
            Hour | Minute | Second | Millisecond | Microsecond => 0,
            Epoch => return Value::Real((n * 86400) as f64),
            Julian => return Value::Real((n + 2440588) as f64),
            Week | IsoYear | YearWeek => {
                // ISO years are named for the year containing the week's Thursday.
                let thursday = n + 4 - weekday;
                let year = civil(thursday).0;
                let week = (thursday - days(year, 1, 1)) / 7 + 1;
                match self {
                    IsoYear => year,
                    Week => week,
                    _ => year * 100 + if year > 0 { week } else { -week },
                }
            }
        })
    }

    fn diff(self, a: Date, b: Date) -> Result<Value> {
        use Part::*;
        let n = i64::from(b.0) - i64::from(a.0);
        let units = match self {
            Day => 1,
            Week => return Ok(Value::BigInt(n / 7)),
            Hour => 24,
            Minute => 1440,
            Second => 86400,
            Millisecond => 86400000,
            Microsecond => 86400000000,
            Year | Quarter | Month => {
                let index = |date: Date| {
                    let (y, m, _) = civil(date.0.into());
                    match self {
                        Year => y,
                        Quarter => y * 4 + (m - 1) / 3,
                        _ => y * 12 + m - 1,
                    }
                };
                return Ok(Value::BigInt(index(b) - index(a)));
            }
            _ => return Err("unsupported date_diff unit".into()),
        };
        n.checked_mul(units)
            .map(Value::BigInt)
            .ok_or_else(|| Error::Overflow("Overflow in date difference".into()))
    }
}

impl Parser {
    pub(super) fn calendar(&mut self, depth: u8) -> Result<Option<Expr>> {
        use Calendar::*;
        let [Token::Word(w), Token::LParen, ..] = self.tokens.as_slice() else {
            return Ok(None);
        };
        if w.quote_style.is_some() {
            return Ok(None);
        }
        let name = w.value.to_ascii_lowercase();
        let function = match name.as_str() {
            "make_date" => Make,
            "isfinite" => Finite,
            "isinf" => Infinite,
            "last_day" => LastDay,
            "extract" | "date_part" | "datepart" | "date_diff" | "datediff" => {
                let part = match self.tokens.as_slice().get(2) {
                    Some(Token::Word(w)) if name == "extract" => &w.value,
                    Some(Token::SingleQuotedString(s)) => s,
                    _ => return Err("expected constant date part".into()),
                };
                let unit =
                    self::Part::parse(&part.to_ascii_lowercase()).ok_or("unsupported date part")?;
                if name.ends_with("diff") {
                    use self::Part::*;
                    if !matches!(
                        unit,
                        Year | Quarter
                            | Month
                            | Week
                            | Day
                            | Hour
                            | Minute
                            | Second
                            | Millisecond
                            | Microsecond
                    ) {
                        return Err("unsupported date_diff unit".into());
                    }
                    Diff(unit)
                } else {
                    Part(unit)
                }
            }
            _ => match self::Part::parse(&name) {
                Some(p) => Part(p),
                None => return Ok(None),
            },
        };
        self.tokens.next();
        self.tokens.next();
        if name == "extract" {
            self.tokens.next();
            self.require("from")?;
        } else if matches!(
            name.as_str(),
            "date_part" | "datepart" | "date_diff" | "datediff"
        ) {
            self.tokens.next();
            self.expect(Token::Comma)?;
        }
        let mut args = vec![self.expr(0, depth + 1)?];
        if matches!(function, Diff(_)) {
            self.expect(Token::Comma)?;
            args.push(self.expr(0, depth + 1)?);
        } else if matches!(function, Make) && self.eat(Token::Comma) {
            args.push(self.expr(0, depth + 1)?);
            self.expect(Token::Comma)?;
            args.push(self.expr(0, depth + 1)?);
        }
        self.expect(Token::RParen)?;
        Ok(Some(Expr::Calendar(function, args)))
    }
}

impl Calendar {
    pub(super) fn ty(self) -> Type {
        match self {
            Self::Finite | Self::Infinite => Type::Bool,
            Self::Make | Self::LastDay => Type::Date,
            Self::Part(Part::Epoch | Part::Julian) => Type::Double,
            _ => Type::BigInt,
        }
    }

    pub(super) fn check(self, t: Type) -> Result<()> {
        let valid = match self {
            Self::Make => t.integer(),
            Self::Finite | Self::Infinite
                if t.integer()
                    || matches!(
                        t,
                        Type::Float | Type::Double | Type::Decimal(..) | Type::BigNum
                    ) =>
            {
                true
            }
            _ => t == Type::Date,
        };
        if t == Type::Null || valid {
            Ok(())
        } else {
            Err("invalid calendar argument".into())
        }
    }

    pub(super) fn eval(self, args: &[Expr], row: &[Value]) -> Result<Value> {
        let first = args[0].eval(row)?;
        if first == Value::Null {
            return Ok(Value::Null);
        }
        if !matches!(first, Value::Date(_)) {
            match self {
                Self::Finite => return Ok(Value::Bool(first.real()?.is_finite())),
                Self::Infinite => return Ok(Value::Bool(first.real()?.is_infinite())),
                _ => {}
            }
        }
        if matches!(self, Self::Make) {
            let integer = |v: Value| {
                v.integer()
                    .and_then(|n| i64::try_from(n).ok())
                    .ok_or(Error::Range("Date out of range"))
            };
            let y = integer(first)?;
            if args.len() == 1 {
                return Ok(Value::Date(Date(
                    i32::try_from(y).map_err(|_| Error::Range("Date out of range"))?,
                )));
            }
            let (m, d) = (args[1].eval(row)?, args[2].eval(row)?);
            if m == Value::Null || d == Value::Null {
                return Ok(Value::Null);
            }
            return Date::new(y, integer(m)?, integer(d)?)
                .map(Value::Date)
                .ok_or(Error::Range("Date out of range"));
        }
        let Value::Date(date) = first else {
            return Err("expected DATE".into());
        };
        Ok(match self {
            Self::Finite => Value::Bool(date.finite()),
            Self::Infinite => Value::Bool(!date.finite()),
            _ if !date.finite() => Value::Null,
            Self::Part(part) => part.extract(date),
            Self::Diff(part) => match args[1].eval(row)? {
                Value::Date(end) if end.finite() => part.diff(date, end)?,
                Value::Date(_) | Value::Null => Value::Null,
                _ => return Err("expected DATE".into()),
            },
            Self::LastDay => {
                let (y, m, _) = civil(date.0.into());
                let end = days(y + m / 12, m % 12 + 1, 1) - 1;
                let (y, m, d) = civil(end);
                Value::Date(Date::new(y, m, d).ok_or(Error::Range("Date out of range"))?)
            }
            Self::Make => unreachable!(),
        })
    }
}

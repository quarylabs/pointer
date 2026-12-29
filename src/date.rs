use super::structs::{Schema, Struct};
use super::{Error, Expr, Parser, Result, Token, Type, Value};
use std::{fmt, sync::Arc};

/// Signed days since 1970-01-01. DuckDB reserves ±INT_MAX, not INT_MIN.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Date(i32);

enum ParseError {
    Format,
    Range,
    Zone,
}
use ParseError::{Format, Range};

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
    pub(crate) fn text(self) -> String {
        if !self.finite() {
            return self.to_string();
        }
        let (y, m, d) = civil(self.0.into());
        if !(1..=9999).contains(&y) {
            return self.to_string();
        }
        // Emit fixed-width ISO fields directly into the VARCHAR allocation.
        fn pair(n: i64) -> [u8; 2] {
            [b'0' + (n / 10) as u8, b'0' + (n % 10) as u8]
        }
        let [y1, y2] = pair(y / 100);
        let [y3, y4] = pair(y % 100);
        let [m1, m2] = pair(m);
        let [d1, d2] = pair(d);
        String::from_utf8(vec![y1, y2, y3, y4, b'-', m1, m2, b'-', d1, d2]).unwrap()
    }

    pub(crate) fn finite(self) -> bool {
        self.0.unsigned_abs() != i32::MAX as u32
    }

    fn new(y: i64, m: i64, d: i64) -> Option<Self> {
        if !(-5877641..=5881580).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
            return None;
        }
        let n = days(y, m, d);
        if d > 28 && civil(n) != (y, m, d) {
            return None;
        }
        let date = Self(i32::try_from(n).ok()?);
        date.finite().then_some(date)
    }

    pub(crate) fn parse(s: &str) -> Result<Self> {
        // The usual ISO layout needs neither separator searches nor suffix parsing.
        if let [a, b, c, d, b'-', e, f, b'-', g, h] = *s.trim_ascii().as_bytes()
            && a.is_ascii_digit()
        {
            fn pair(a: u8, b: u8) -> Result<i64> {
                if !a.is_ascii_digit() || !b.is_ascii_digit() {
                    return Err(Error::Conversion("invalid date field format"));
                }
                Ok(i64::from((a - b'0') * 10 + (b - b'0')))
            }
            return Self::new(pair(a, b)? * 100 + pair(c, d)?, pair(e, f)?, pair(g, h)?)
                .ok_or(Error::Conversion("date field value out of range"));
        }
        Self::parse_datetime(s, false)
            .map(|(date, _)| date)
            .map_err(|e| match e {
                Format => Error::Conversion("invalid date field format"),
                Range => Error::Conversion("date field value out of range"),
                ParseError::Zone => "unsupported DATE time zone".into(),
            })
    }

    fn parse_datetime(s: &str, timestamp: bool) -> std::result::Result<(Self, i64), ParseError> {
        let s = s.trim_ascii();
        let (neg, s) = s.strip_prefix('-').map_or((false, s), |s| (true, s));
        if s.eq_ignore_ascii_case("epoch") {
            return Ok((Self(0), 0));
        }
        if s.eq_ignore_ascii_case("inf") || s.eq_ignore_ascii_case("infinity") {
            return Ok((Self(if neg { -i32::MAX } else { i32::MAX }), 0));
        }
        let sep = s.find(['-', '/', '\\', ' ']).ok_or(Format)?;
        let (year, rest) = s.split_at(sep);
        let (month, day) = rest[1..].split_once(&rest[..1]).ok_or(Format)?;
        let (day, suffix) = day.split_at(day.bytes().take_while(u8::is_ascii_digit).count());
        let bc = suffix
            .get(..5)
            .is_some_and(|s| s.eq_ignore_ascii_case(" (bc)"));
        let suffix = if bc { &suffix[5..] } else { suffix };
        let clock = if !suffix.is_empty() {
            let time = suffix
                .strip_prefix([' ', 'T'])
                .ok_or(Format)?
                .trim_ascii_start();
            parse_time(time, timestamp)?
        } else {
            0
        };
        if year.is_empty()
            || month.len() > 2
            || day.len() > 2
            || ![year, month, day]
                .iter()
                .all(|v| v.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(Format);
        }
        let y = year.parse::<i64>().map_err(|_| Range)?;
        if bc && (neg || y == 0) {
            return Err(Format);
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
            month.parse().map_err(|_| Format)?,
            day.parse().map_err(|_| Format)?,
        )
        .map(|date| (date, clock))
        .ok_or(Range)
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
        let (date, offset) = match (l, op, r) {
            (Value::Date(a), Token::Minus, Value::Date(b)) => {
                return Ok(Value::BigInt(i64::from(a.0) - i64::from(b.0)));
            }
            (Value::Date(d), Token::Plus | Token::Minus, Value::Int(n))
            | (Value::Int(n), Token::Plus, Value::Date(d)) => (*d, i64::from(*n)),
            (Value::Date(d), _, n) | (n, _, Value::Date(d)) => {
                Self::result_type(l.ty(), op, r.ty())?;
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
        if n <= -i64::from(i32::MAX) || n >= i64::from(i32::MAX) {
            return Err(Error::Range("Date out of range"));
        }
        Ok(Value::Date(Self(n as i32)))
    }
}

const SECOND: i64 = 1_000_000;
const DAY: i64 = 86_400 * SECOND;
const TS_RANGE: Error = Error::Conversion("timestamp field value out of range");

// TIMESTAMP validates numeric offsets but keeps the local wall clock.
fn valid_offset(zone: &str) -> bool {
    if zone == "Z" {
        return true;
    }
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

fn parse_time(time: &str, timestamp: bool) -> std::result::Result<i64, ParseError> {
    let (time, zone) = time.split_at(time.find(['+', '-', 'Z', ' ']).unwrap_or(time.len()));
    let field = |s: &str, width: usize| {
        if s.is_empty()
            || s.len() > width
            || (!timestamp && s.len() != 2)
            || !s.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Format);
        }
        s.parse::<i64>().map_err(|_| Format)
    };
    let (hour, rest) = time.split_once(':').ok_or(Format)?;
    let (minute, second) = rest.split_once(':').unwrap_or((rest, "00"));
    let (second, fraction) = match second.split_once('.') {
        Some((s, f)) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => (s, f),
        Some(_) => return Err(Format),
        None => (second, ""),
    };
    let (h, m, s) = (field(hour, 10)?, field(minute, 2)?, field(second, 2)?);
    if m >= 60 || s >= 60 {
        return Err(Format);
    }
    if h > 24 || (!timestamp && h == 24 && fraction.contains(|c| c != '0')) {
        return Err(if timestamp { Range } else { Format });
    }
    if !zone.is_empty() {
        let named = timestamp
            && zone.strip_prefix(' ').is_some_and(|s| {
                !s.is_empty()
                    && s.bytes().all(|c| {
                        c.is_ascii_alphanumeric() || matches!(c, b'/' | b'_' | b'+' | b'-' | b':')
                    })
            });
        if !valid_offset(zone) && !named {
            return Err(Format);
        }
        if !timestamp {
            return Err(ParseError::Zone);
        }
    }
    // Round decimal digits directly, including ties with arbitrarily long tails.
    let mut micros = 0;
    for digit in fraction.bytes().chain(std::iter::repeat(b'0')).take(6) {
        micros = 10 * micros + i64::from(digit - b'0');
    }
    if let Some(&next) = fraction.as_bytes().get(6)
        && (next > b'5'
            || (next == b'5' && (micros % 2 != 0 || fraction[7..].contains(|c| c != '0'))))
    {
        micros += 1;
    }
    let clock = ((h * 60 + m) * 60 + s) * SECOND + micros;
    if clock > DAY {
        return Err(if timestamp { Range } else { Format });
    }
    Ok(clock)
}

/// Microseconds from the Unix epoch; ±i64::MAX represent infinity.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct Timestamp(i64);

impl Timestamp {
    pub(crate) fn new(date: Date, clock: i64) -> Result<Self> {
        if !date.finite() {
            return Ok(Self(i64::from(date.0.signum()) * i64::MAX));
        }
        // Midnight of the first representable day is below i64::MIN.
        let n = i128::from(date.0) * i128::from(DAY) + i128::from(clock);
        i64::try_from(n)
            .ok()
            .filter(|n| n.unsigned_abs() != i64::MAX as u64)
            .map(Self)
            .ok_or(TS_RANGE)
    }
    pub(crate) fn parse(s: &str) -> Result<Self> {
        let (date, clock) = Date::parse_datetime(s, true).map_err(|e| match e {
            Range => TS_RANGE,
            ParseError::Zone => "unsupported TIMESTAMP zone".into(),
            _ => Error::Conversion("invalid timestamp field format"),
        })?;
        Self::new(date, clock)
    }
    pub(crate) fn date(self) -> Date {
        if self.0.unsigned_abs() == i64::MAX as u64 {
            Date(self.0.signum() as i32 * i32::MAX)
        } else {
            Date(self.0.div_euclid(DAY) as i32)
        }
    }
    fn clock(self) -> i64 {
        self.0.rem_euclid(DAY)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let date = self.date();
        date.fmt(f)?;
        if !date.finite() {
            return Ok(());
        }
        let secs = self.clock() / SECOND;
        write!(
            f,
            " {:02}:{:02}:{:02}",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        )?;
        let fraction = self.clock() % SECOND;
        if fraction != 0 {
            write!(f, ".{}", format!("{fraction:06}").trim_end_matches('0'))?;
        }
        Ok(())
    }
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

impl Date {
    fn weekday(self) -> i64 {
        (i64::from(self.0) + 4).rem_euclid(7)
    }

    fn iso_week(self) -> (i64, i64) {
        // The week's Thursday determines the ISO year, even across DATE limits.
        let n = i64::from(self.0);
        let thursday = n + 3 - (n + 3).rem_euclid(7);
        let year = civil(thursday).0;
        (year, (thursday - days(year, 1, 1)) / 7 + 1)
    }

    fn strftime(self, clock: i64, pattern: &str) -> Result<String> {
        use fmt::Write;
        let (y, m, d) = civil(self.0.into());
        let doy = i64::from(self.0) - days(y, 1, 1);
        let mut out = String::new();
        let mut chars = pattern.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match chars.next().ok_or("incomplete strftime format")? {
                '%' => out.push('%'),
                unit @ ('Y' | 'G') => {
                    let year = if unit == 'Y' { y } else { self.iso_week().0 };
                    if year < 0 {
                        write!(out, "{year}").unwrap()
                    } else {
                        write!(out, "{year:04}").unwrap()
                    }
                }
                'A' => out.push_str(WEEKDAYS[self.weekday() as usize]),
                'B' => out.push_str(MONTHS[(m - 1) as usize]),
                'j' => write!(out, "{:03}", doy + 1).unwrap(),
                unit => {
                    let n = match unit {
                        'm' => m,
                        'd' => d,
                        'H' => clock / (3600 * SECOND),
                        'M' => clock / (60 * SECOND) % 60,
                        'S' => clock / SECOND % 60,
                        'V' => self.iso_week().1,
                        'U' => (doy + 7 - self.weekday()) / 7,
                        'W' => (doy + 7 - (self.weekday() + 6) % 7) / 7,
                        _ => return Err("unsupported strftime format".into()),
                    };
                    write!(out, "{n:02}").unwrap();
                }
            }
        }
        Ok(out)
    }
}

#[derive(Clone)]
pub(super) enum Calendar {
    Make,
    Finite,
    Infinite,
    LastDay,
    Parts(Vec<Part>, Arc<Schema>),
    Compare(Box<[Projection; 2]>, bool),
    MonthName,
    DayName,
    Strftime(Option<String>),
    Part(Part),
    Trunc(TruncUnit),
    Diff(Part),
}

#[derive(Clone, Copy)]
pub(super) enum TruncUnit {
    Literal(Part),
    ConstantRow,
    Dynamic,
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
    fn ty(self) -> Type {
        match self {
            Self::Epoch | Self::Julian => Type::Double,
            _ => Type::BigInt,
        }
    }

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

    const UNSUPPORTED_TRUNC: &'static str = "Specifier type not implemented for DATETRUNC";

    fn trunc_unit(name: &str) -> Result<Option<Self>> {
        use Part::*;
        // Specifier aliases are not standalone scalar function names.
        Ok(Some(match name.to_ascii_lowercase().as_str() {
            "y" | "yr" | "yrs" | "years" => Year,
            "quarters" => Quarter,
            "mon" | "mons" | "months" => Month,
            "w" | "weeks" => Week,
            "d" | "days" => Day,
            "jd" => Julian,
            "dec" | "decs" | "decades" => Decade,
            "c" | "cent" | "centuries" => Century,
            "mil" | "mils" | "millennia" | "millenniums" | "millenium" => Millennium,
            "h" | "hr" | "hrs" | "hours" => Hour,
            "m" | "min" | "mins" | "minutes" => Minute,
            "s" | "sec" | "secs" | "seconds" => Second,
            "ms" | "msec" | "msecs" | "msecond" | "mseconds" => Millisecond,
            "us" | "usec" | "usecs" | "usecond" | "useconds" => Microsecond,
            "era" | "timezone" | "timezone_hour" | "timezone_minute" => {
                return Ok(None);
            }
            unit => Self::parse(unit).ok_or_else(|| {
                Error::DatePartConversion(format!("extract specifier \"{name}\" not recognized"))
            })?,
        }))
    }

    fn truncate(self, date: Date, clock: i64, timestamp: bool) -> Result<Timestamp> {
        use Part::*;
        let width = match self {
            Microsecond => Some(1),
            Millisecond => Some(1000),
            Second | Epoch => Some(SECOND),
            Minute => Some(60 * SECOND),
            Hour => Some(3600 * SECOND),
            Day | Dow | IsoDow | Doy | Julian => Some(DAY),
            _ => None,
        };
        if timestamp && let Some(width) = width {
            // The clock is nonnegative even before the epoch.
            return Timestamp::new(date, clock - clock % width)
                .map_err(|_| Error::Conversion("Date out of range in timestamp conversion"));
        }
        let n = i64::from(date.0);
        let start = match self {
            Week | YearWeek => n - (n + 3).rem_euclid(7),
            IsoYear => {
                let jan4 = days(date.iso_week().0, 1, 4);
                jan4 - (jan4 + 3).rem_euclid(7)
            }
            Millennium | Century | Decade | Year | Quarter | Month => {
                let (y, m, _) = civil(n);
                match self {
                    Millennium => days(y / 1000 * 1000, 1, 1),
                    Century => days(y / 100 * 100, 1, 1),
                    Decade => days(y / 10 * 10, 1, 1),
                    Year => days(y, 1, 1),
                    Quarter => days(y, (m - 1) / 3 * 3 + 1, 1),
                    _ => days(y, m, 1),
                }
            }
            Era => unreachable!(),
            _ => n,
        };
        if start != n && start <= -i64::from(i32::MAX) {
            return Err(Error::Range("Date out of range"));
        }
        Timestamp::new(Date(start as i32), 0)
            .map_err(|_| Error::Conversion("Date and time not in timestamp range"))
    }

    fn extract(self, date: Date, clock: i64) -> Value {
        self.extract_fields(date, clock, civil(date.0.into()))
    }

    fn extract_fields(self, date: Date, clock: i64, (y, m, d): (i64, i64, i64)) -> Value {
        use Part::*;
        let n = i64::from(date.0);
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
            Hour => clock / (3600 * SECOND),
            Minute => clock / (60 * SECOND) % 60,
            Second => clock / SECOND % 60,
            Millisecond => clock % (60 * SECOND) / 1000,
            Microsecond => clock % (60 * SECOND),
            Epoch if clock == 0 => return Value::Real((n * 86400) as f64),
            Epoch => {
                return Value::Real(
                    (i128::from(n) * i128::from(DAY) + i128::from(clock)) as f64 / SECOND as f64,
                );
            }
            Julian => return Value::Real((n + 2440588) as f64 + clock as f64 / DAY as f64),
            Week | IsoYear | YearWeek => {
                // ISO years are named for the year containing the week's Thursday.
                let (year, week) = date.iso_week();
                match self {
                    IsoYear => year,
                    Week => week,
                    _ => year * 100 + if year > 0 { week } else { -week },
                }
            }
        })
    }

    fn diff(self, (a, start): (Date, i64), (b, end): (Date, i64)) -> Result<Value> {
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
        // Count boundaries, not elapsed intervals. The day and clock
        // are split using Euclidean division even before the epoch.
        let unit = DAY / units;
        i64::try_from(i128::from(n) * i128::from(units) + i128::from(end / unit - start / unit))
            .ok()
            .map(Value::BigInt)
            .ok_or_else(|| Error::Overflow("Overflow in date difference".into()))
    }
}

impl Parser {
    fn calendar_parts(&mut self) -> Result<Calendar> {
        let mut fields = Vec::new();
        let mut parts = Vec::new();
        loop {
            let Some(Token::SingleQuotedString(name)) = self.tokens.next() else {
                return Err("expected nonempty list of constant date parts".into());
            };
            let part = Part::parse(&name.to_ascii_lowercase()).ok_or("unsupported date part")?;
            fields.push((Some(name), part.ty()));
            parts.push(part);
            if !self.eat(Token::Comma) || self.peek() == &Token::RBracket {
                break;
            }
        }
        self.expect(Token::RBracket)?;
        let Type::Struct(schema) = Schema::checked(true, fields)? else {
            unreachable!()
        };
        Ok(Calendar::Parts(parts, schema))
    }

    pub(super) fn calendar(&mut self, depth: u8) -> Result<Option<Expr>> {
        use Calendar::*;
        let [Token::Word(w), Token::LParen, ..] = self.tokens.as_slice() else {
            return Ok(None);
        };
        if w.quote_style.is_some() {
            return Ok(None);
        }
        let name = w.value.to_ascii_lowercase();
        let trunc = matches!(name.as_str(), "date_trunc" | "datetrunc");
        if trunc || matches!(name.as_str(), "date_part" | "datepart" | "strftime") {
            self.tokens.next();
            self.tokens.next();
            let (function, date) = if trunc || name == "strftime" {
                let first = self.expr(0, depth + 1)?;
                self.expect(Token::Comma)?;
                let second = self.expr(0, depth + 1)?;
                fn text_literal(expr: Expr) -> Expr {
                    match expr {
                        Expr::Cast(inner, Type::Text, trying) => match text_literal(*inner) {
                            literal @ Expr::Literal(Value::Text(_) | Value::Null) => literal,
                            other => Expr::Cast(Box::new(other), Type::Text, trying),
                        },
                        other => other,
                    }
                }
                if trunc {
                    self.expect(Token::RParen)?;
                    return Ok(Some(Expr::Calendar(
                        Trunc(TruncUnit::Dynamic),
                        vec![second, first],
                    )));
                }
                let (pattern, date) = match (text_literal(first), text_literal(second)) {
                    (date, Expr::Literal(Value::Text(pattern)))
                    | (Expr::Literal(Value::Text(pattern)), date) => (Some(pattern), date),
                    (date, Expr::Literal(Value::Null)) | (Expr::Literal(Value::Null), date) => {
                        (None, date)
                    }
                    _ => return Err("expected constant strftime format".into()),
                };
                // Validate even when the source has no finite rows.
                if let Some(pattern) = &pattern {
                    Date(0).strftime(0, pattern)?;
                }
                (Strftime(pattern), date)
            } else {
                let function = if self.eat(Token::LBracket) {
                    self.calendar_parts()?
                } else if let Some(Token::SingleQuotedString(unit)) = self.tokens.next() {
                    Part(
                        self::Part::parse(&unit.to_ascii_lowercase())
                            .ok_or("unsupported date part")?,
                    )
                } else {
                    return Err("expected constant date part".into());
                };
                self.expect(Token::Comma)?;
                (function, self.expr(0, depth + 1)?)
            };
            self.expect(Token::RParen)?;
            return Ok(Some(Expr::Calendar(function, vec![date])));
        }
        let function = match name.as_str() {
            "make_date" => Make,
            "isfinite" => Finite,
            "isinf" => Infinite,
            "last_day" => LastDay,
            "monthname" => MonthName,
            "dayname" => DayName,
            "extract" | "date_diff" | "datediff" => {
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
        } else if matches!(name.as_str(), "date_diff" | "datediff") {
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

// A bound projection reads a single temporal column. A packed row of
// scalar parts has NULL fields on NULL input; DATE_PART itself returns NULL.
#[derive(Clone)]
pub(super) struct Projection {
    parts: Vec<Part>,
    packed: bool,
}

impl Projection {
    fn bind(expr: &Expr, columns: &[Type]) -> Option<(Self, Expr)> {
        let (parts, slot, packed) = match expr {
            Expr::Calendar(Calendar::Parts(parts, _), args) => {
                let Expr::Slot(i) = args[0] else { return None };
                (parts.clone(), i, false)
            }
            Expr::StructCall(super::StructFn::Pack(..), args, _) => {
                let mut slot = None;
                let mut parts = Vec::with_capacity(args.len());
                for arg in args {
                    let Expr::Calendar(Calendar::Part(part), inputs) = arg else {
                        return None;
                    };
                    let Expr::Slot(i) = inputs[0] else {
                        return None;
                    };
                    if *slot.get_or_insert(i) != i {
                        return None;
                    }
                    parts.push(*part);
                }
                (parts, slot?, true)
            }
            _ => return None,
        };
        if !matches!(columns[slot], Type::Date | Type::Timestamp) {
            return None;
        }
        Some((Self { parts, packed }, Expr::Slot(slot)))
    }

    fn fields(&self, input: &Value) -> Result<Option<Fields>> {
        let (date, clock) = match input {
            Value::Date(d) => (*d, 0),
            Value::Timestamp(t) => (t.date(), t.clock()),
            Value::Null if self.packed => return Ok(Some(Fields::Nulls)),
            Value::Null => return Ok(None),
            _ => return Err("expected DATE or TIMESTAMP".into()),
        };
        Ok(Some(Fields::new(date, clock)))
    }
}

enum Fields {
    Nulls,
    Finite(Date, i64, (i64, i64, i64)),
}

impl Fields {
    fn new(date: Date, clock: i64) -> Self {
        if date.finite() {
            Self::Finite(date, clock, civil(date.0.into()))
        } else {
            Self::Nulls
        }
    }

    fn extract(&self, part: Part) -> Value {
        match *self {
            Self::Finite(date, clock, civil) => part.extract_fields(date, clock, civil),
            Self::Nulls => Value::Null,
        }
    }
}

impl Calendar {
    pub(super) fn bind_trunc(
        &mut self,
        args: &mut Vec<Expr>,
        names: &[super::Binding],
    ) -> Result<()> {
        let Self::Trunc(unit) = self else {
            return Ok(());
        };
        // Fold successful constants before resolving the unit. A failed cast
        // stays lazy, since another argument may be NULL.
        for arg in args.iter_mut() {
            if !matches!(arg, Expr::Literal(_))
                && arg.depends_only_on(None)
                && let Ok(value) = arg.eval(&[])
            {
                *arg = Expr::Literal(value);
            }
        }
        if !matches!(args[0], Expr::Literal(Value::Null))
            && let Some(Expr::Literal(Value::Text(name))) = args.get(1)
        {
            *unit = TruncUnit::Literal(Part::trunc_unit(name)?.ok_or(Part::UNSUPPORTED_TRUNC)?);
            args.pop();
        } else if args.len() == 2 && !names.is_empty() && names.iter().all(|b| b.constant) {
            // Keep slots for grouping checks and defer validation until a row survives WHERE.
            *unit = TruncUnit::ConstantRow;
        }
        Ok(())
    }

    pub(super) fn comparison(l: &Expr, op: &Token, r: &Expr, columns: &[Type]) -> Option<Expr> {
        if !matches!(op, Token::Eq | Token::Neq) {
            return None;
        }
        let (a, x) = Projection::bind(l, columns)?;
        let (b, y) = Projection::bind(r, columns)?;
        Some(Expr::Calendar(
            Self::Compare(Box::new([a, b]), *op == Token::Neq),
            vec![x, y],
        ))
    }

    pub(super) fn ty(&self) -> Type {
        match self {
            Self::Finite | Self::Infinite | Self::Compare(..) => Type::Bool,
            Self::Make | Self::LastDay => Type::Date,
            Self::Trunc(_) => Type::Timestamp,
            Self::Parts(_, schema) => Type::Struct(schema.clone()),
            Self::Part(part) => part.ty(),
            Self::MonthName | Self::DayName | Self::Strftime(_) => Type::Text,
            _ => Type::BigInt,
        }
    }

    pub(super) fn check(&self, index: usize, t: Type) -> Result<()> {
        let valid = match self {
            Self::Trunc(_) if index == 1 => t == Type::Text,
            Self::Make => t.integer(),
            _ => t.temporal(),
        };
        if t == Type::Null || valid {
            Ok(())
        } else {
            Err("invalid calendar argument".into())
        }
    }

    pub(super) fn eval(&self, args: &[Expr], row: &[Value]) -> Result<Value> {
        if matches!(self, Self::Trunc(_))
            && args.iter().any(|a| matches!(a, Expr::Literal(Value::Null)))
        {
            return Ok(Value::Null);
        }
        if let Self::Compare(pair, negated) = self {
            let [a, b] = pair.as_ref();
            let [Expr::Slot(i), Expr::Slot(j)] = args else {
                unreachable!()
            };
            let (Some(x), Some(y)) = (a.fields(&row[*i])?, b.fields(&row[*j])?) else {
                return Ok(Value::Null);
            };
            for (&left, &right) in a.parts.iter().zip(&b.parts) {
                if x.extract(left) != y.extract(right) {
                    return Ok(Value::Bool(*negated));
                }
            }
            return Ok(Value::Bool(!negated));
        }
        if let Self::Part(part) = self
            && let Expr::Slot(i) = args[0]
            && let Value::Date(date) = row[i]
        {
            return Ok(if date.finite() {
                part.extract(date, 0)
            } else {
                Value::Null
            });
        }
        if let (Self::Make, [year, month, day]) = (self, args) {
            // Read simple components without recursively materializing each operand.
            // Leave NULLs, errors and wider integers to the normal evaluator.
            let component = |arg: &Expr| match arg {
                Expr::Literal(Value::Int(n)) => Some(i64::from(*n)),
                Expr::Literal(Value::BigInt(n)) => Some(*n),
                Expr::Calendar(Self::Part(part), input) => {
                    let Expr::Slot(i) = input[0] else { return None };
                    let Value::Date(date) = row[i] else {
                        return None;
                    };
                    if !date.finite() {
                        return None;
                    }
                    match part.extract(date, 0) {
                        Value::BigInt(n) => Some(n),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(y) = component(year)
                && let Some(m) = component(month)
                && let Some(d) = component(day)
            {
                return Date::new(y, m, d)
                    .map(Value::Date)
                    .ok_or(Error::Range("Date out of range"));
            }
        }
        let first = args[0].eval(row)?;
        if first == Value::Null {
            return Ok(Value::Null);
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
        let parts = |value| -> Result<(Date, i64)> {
            match value {
                Value::Date(d) => Ok((d, 0)),
                Value::Timestamp(t) => Ok((t.date(), t.clock())),
                _ => Err("expected DATE or TIMESTAMP".into()),
            }
        };
        let timestamp = matches!(first, Value::Timestamp(_));
        let (date, clock) = parts(first)?;
        Ok(match self {
            Self::Trunc(unit) => {
                let part = match unit {
                    TruncUnit::Literal(part) => Some(*part),
                    TruncUnit::ConstantRow | TruncUnit::Dynamic => match args[1].eval(row)? {
                        Value::Null => return Ok(Value::Null),
                        Value::Text(s) => Part::trunc_unit(&s)?,
                        _ => return Err("expected VARCHAR date part".into()),
                    },
                };
                // Dynamic units must be recognized, but infinity needs no truncation operator.
                if !date.finite() && (part.is_some() || matches!(unit, TruncUnit::Dynamic)) {
                    return Timestamp::new(date, 0).map(Value::Timestamp);
                }
                Value::Timestamp(
                    part.ok_or(Part::UNSUPPORTED_TRUNC)?
                        .truncate(date, clock, timestamp)?,
                )
            }
            Self::Finite => Value::Bool(date.finite()),
            Self::Infinite => Value::Bool(!date.finite()),
            Self::Parts(parts, schema) => {
                let fields = Fields::new(date, clock);
                let values = parts.iter().map(|&part| fields.extract(part)).collect();
                Value::Struct(Arc::new(Struct {
                    schema: schema.clone(),
                    values,
                }))
            }
            Self::Strftime(None) => Value::Null,
            Self::Strftime(Some(_)) if !date.finite() => Value::Text(date.to_string()),
            Self::Strftime(Some(pattern)) => Value::Text(date.strftime(clock, pattern)?),
            _ if !date.finite() => Value::Null,
            Self::MonthName => Value::Text(MONTHS[(civil(date.0.into()).1 - 1) as usize].into()),
            Self::DayName => Value::Text(WEEKDAYS[date.weekday() as usize].into()),
            Self::Part(part) => part.extract(date, clock),
            Self::Diff(part) => {
                let end = args[1].eval(row)?;
                if end == Value::Null {
                    return Ok(Value::Null);
                }
                let end = parts(end)?;
                if !end.0.finite() {
                    return Ok(Value::Null);
                }
                part.diff((date, clock), end)?
            }
            Self::LastDay => {
                let (y, m, _) = civil(date.0.into());
                let end = days(y + m / 12, m % 12 + 1, 1) - 1;
                let (y, m, d) = civil(end);
                Value::Date(Date::new(y, m, d).ok_or(Error::Range("Date out of range"))?)
            }
            Self::Make | Self::Compare(..) => unreachable!(),
        })
    }
}

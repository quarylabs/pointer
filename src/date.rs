use super::{Error, Expr, Parser, Result, Token, Type, Value};
use std::fmt;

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
    pub(crate) fn finite(self) -> bool {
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
        Self::parse_datetime::<6>(s, false)
            .map(|(date, _)| date)
            .map_err(|e| match e {
                Format => Error::Conversion("invalid date field format"),
                Range => Error::Conversion("date field value out of range"),
                ParseError::Zone => "unsupported DATE time zone".into(),
            })
    }

    fn parse_datetime<const DIGITS: usize>(
        s: &str,
        timestamp: bool,
    ) -> std::result::Result<(Self, i64), ParseError> {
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
            parse_time::<DIGITS>(time, timestamp)?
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

fn parse_time<const DIGITS: usize>(
    time: &str,
    timestamp: bool,
) -> std::result::Result<i64, ParseError> {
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
    let mut ticks = 0;
    for digit in fraction.bytes().chain(std::iter::repeat(b'0')).take(DIGITS) {
        ticks = 10 * ticks + i64::from(digit - b'0');
    }
    if let Some(&next) = fraction.as_bytes().get(DIGITS)
        && (next > b'5'
            || (next == b'5' && (ticks % 2 != 0 || fraction[DIGITS + 1..].contains(|c| c != '0'))))
    {
        ticks += 1;
    }
    let scale = 10_i64.pow(DIGITS as u32 - 6);
    let clock = ((h * 60 + m) * 60 + s) * SECOND * scale + ticks;
    if clock / scale > DAY {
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
        let (date, clock) = Date::parse_datetime::<6>(s, true).map_err(|e| match e {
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

pub type TimestampS = ReducedTimestamp<SECOND>;
pub type TimestampMs = ReducedTimestamp<1_000>;

/// Whole ticks from the Unix epoch; finite values must widen back to TIMESTAMP.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct ReducedTimestamp<const MICROS_PER_TICK: i64>(i64);

impl<const UNIT: i64> ReducedTimestamp<UNIT> {
    pub(crate) fn round(Timestamp(us): Timestamp) -> Result<Self> {
        if us.unsigned_abs() == i64::MAX as u64 {
            return Ok(Self(us));
        }
        let ticks = round_ticks(us, UNIT);
        ticks.checked_mul(UNIT).ok_or(Error::Conversion(
            "timestamp can't be cast to lower precision: out of range",
        ))?;
        Ok(Self(ticks))
    }

    pub(crate) fn timestamp(self) -> Timestamp {
        if self.0.unsigned_abs() == i64::MAX as u64 {
            Timestamp(self.0)
        } else {
            Timestamp(self.0 * UNIT)
        }
    }
}

impl<const UNIT: i64> fmt::Display for ReducedTimestamp<UNIT> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.timestamp().fmt(f)
    }
}

// Round half away from the epoch without biasing a near-limit tick count.
fn round_ticks(value: i64, unit: i64) -> i64 {
    let ticks = value / unit;
    if (value % unit).abs() >= unit / 2 {
        ticks + value.signum()
    } else {
        ticks
    }
}

/// Signed nanoseconds since the Unix epoch, reserving ±i64::MAX for infinity.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct TimestampNs(i64);

impl TimestampNs {
    fn finite_ticks(n: i128) -> Option<Self> {
        i64::try_from(n)
            .ok()
            .filter(|n| n.unsigned_abs() != i64::MAX as u64)
            .map(Self)
    }

    pub(crate) fn parse(s: &str) -> Result<Self> {
        let invalid =
            || Error::IntegerConversion(format!("Could not convert string '{s}' to INT64"));
        let (date, clock) = Date::parse_datetime::<9>(s, true).map_err(|_| invalid())?;
        if !date.finite() {
            return Ok(Self(i64::from(date.0.signum()) * i64::MAX));
        }
        // The first representable midnight is later than the first finite instant.
        Self::finite_ticks(i128::from(date.0) * i128::from(DAY * 1000) + i128::from(clock))
            .ok_or_else(invalid)
    }

    pub(crate) fn from_timestamp(Timestamp(us): Timestamp) -> Result<Self> {
        if us.unsigned_abs() == i64::MAX as u64 {
            return Ok(Self(us));
        }
        Self::finite_ticks(i128::from(us) * 1000).ok_or(Error::Conversion(
            "Could not convert Timestamp to higher precision.",
        ))
    }

    fn rounded(self, unit: i64) -> i64 {
        if self.0.unsigned_abs() == i64::MAX as u64 {
            self.0
        } else {
            round_ticks(self.0, unit)
        }
    }

    pub(crate) fn round_reduced<const UNIT: i64>(self) -> ReducedTimestamp<UNIT> {
        ReducedTimestamp(self.rounded(UNIT * 1000))
    }

    pub(crate) fn round_micros(self) -> Timestamp {
        Timestamp(self.rounded(1000))
    }

    pub(crate) fn floor_micros(self) -> Timestamp {
        if self.0.unsigned_abs() == i64::MAX as u64 {
            Timestamp(self.0)
        } else {
            Timestamp(self.0.div_euclid(1000))
        }
    }
}

impl fmt::Display for TimestampNs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.floor_micros().format_clock(f, self.0.rem_euclid(1000))
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.format_clock(f, 0)
    }
}

impl Timestamp {
    fn format_clock(self, f: &mut fmt::Formatter<'_>, nanos: i64) -> fmt::Result {
        let date = self.date();
        write!(f, "{date}")?;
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
        let fraction = (self.clock() % SECOND) * 1000 + nanos;
        if fraction != 0 {
            write!(f, ".{}", format!("{fraction:09}").trim_end_matches('0'))?;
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

#[derive(Clone, Copy)]
pub(super) enum Calendar {
    Make,
    MakeTimestampNs,
    EpochNs,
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

    fn extract(self, date: Date, clock: i64) -> Value {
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
            "make_timestamp_ns" => MakeTimestampNs,
            "epoch_ns" => EpochNs,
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
        let first = self.expr(0, depth + 1)?;
        let first = match (function, first) {
            (MakeTimestampNs, literal @ Expr::Literal(Value::Text(_))) => {
                Expr::Cast(Box::new(literal), Type::BigInt, false)
            }
            (_, arg) => arg,
        };
        let mut args = vec![first];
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
            Self::MakeTimestampNs => Type::TimestampNs,
            Self::Part(Part::Epoch | Part::Julian) => Type::Double,
            _ => Type::BigInt,
        }
    }

    pub(super) fn check(self, t: Type) -> Result<()> {
        let valid = match self {
            Self::Make => t.integer(),
            Self::MakeTimestampNs => matches!(
                t,
                Type::TinyInt
                    | Type::SmallInt
                    | Type::Int
                    | Type::BigInt
                    | Type::UTinyInt
                    | Type::USmallInt
                    | Type::UInt
            ),
            Self::EpochNs => t == Type::TimestampNs,
            _ => t.temporal(),
        };
        if valid || (t == Type::Null && !matches!(self, Self::EpochNs)) {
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
        if matches!(self, Self::MakeTimestampNs) {
            let ticks = first.integer().ok_or("expected BIGINT")?;
            return TimestampNs::finite_ticks(ticks)
                .map(Value::TimestampNs)
                .ok_or_else(|| {
                    Error::IntegerConversion(format!(
                        "Timestamp microseconds out of range: {ticks}"
                    ))
                });
        }
        if matches!(self, Self::EpochNs) {
            let Value::TimestampNs(TimestampNs(ticks)) = first else {
                return Err("expected TIMESTAMP_NS".into());
            };
            return Ok(if ticks.unsigned_abs() == i64::MAX as u64 {
                Value::Null
            } else {
                Value::BigInt(ticks)
            });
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
                Value::TimestampNs(ns) => {
                    let t = ns.floor_micros();
                    Ok((t.date(), t.clock()))
                }
                Value::Timestamp(_) | Value::TimestampS(_) | Value::TimestampMs(_) => {
                    let t = value.as_timestamp()?;
                    Ok((t.date(), t.clock()))
                }
                _ => Err("expected DATE or TIMESTAMP".into()),
            }
        };
        let (date, clock) = parts(first)?;
        Ok(match self {
            Self::Finite => Value::Bool(date.finite()),
            Self::Infinite => Value::Bool(!date.finite()),
            _ if !date.finite() => Value::Null,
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
            Self::Make | Self::MakeTimestampNs | Self::EpochNs => unreachable!(),
        })
    }
}

use super::{
    Calendar, DAY, Error, Expr, Parser, Part, Result, SECOND, Timestamp, Token, Type, Value, civil,
    days, parse_time,
};
use std::{
    cmp::Ordering,
    fmt,
    hash::{Hash, Hasher},
};

const INVALID: Error = Error::Conversion("Could not convert string to INTERVAL");
const RANGE: Error = Error::Range("interval value is out of range");
const DAY_US: i128 = DAY as i128;

/// Calendar fields stay separate: one month compares equal to thirty days,
/// but adding them to a date may give different results.
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Interval {
    months: i32,
    days: i32,
    micros: i64,
}

impl Interval {
    fn key(self) -> i128 {
        (i128::from(self.months) * 30 + i128::from(self.days)) * DAY_US + i128::from(self.micros)
    }
    fn new(months: i128, days: i128, micros: i128) -> Result<Self> {
        Ok(Self {
            months: months.try_into().map_err(|_| RANGE)?,
            days: days.try_into().map_err(|_| RANGE)?,
            micros: micros.try_into().map_err(|_| RANGE)?,
        })
    }
    fn combine(self, r: Self, sign: i128) -> Result<Self> {
        Self::new(
            i128::from(self.months) + sign * i128::from(r.months),
            i128::from(self.days) + sign * i128::from(r.days),
            i128::from(self.micros) + sign * i128::from(r.micros),
        )
    }
    pub(crate) fn negate(self) -> Result<Self> {
        Self::default().combine(self, -1)
    }

    fn qualifier(name: &str) -> Option<Part> {
        use Part::*;
        Some(match name {
            "year" | "years" => Year,
            "month" | "months" => Month,
            "quarter" | "quarters" => Quarter,
            "day" | "days" => Day,
            "week" | "weeks" => Week,
            "hour" | "hours" => Hour,
            "minute" | "minutes" => Minute,
            "second" | "seconds" => Second,
            "millisecond" | "milliseconds" => Millisecond,
            "microsecond" | "microseconds" => Microsecond,
            "decade" | "decades" => Decade,
            "century" | "centuries" => Century,
            "millennium" | "millennia" => Millennium,
            _ => return None,
        })
    }

    pub(super) fn unit(name: &str) -> Option<Part> {
        use Part::*;
        Some(match name {
            "y" | "yr" | "yrs" => Year,
            "mon" | "mons" => Month,
            "d" | "dayofmonth" => Day,
            "w" | "weekofyear" => Week,
            "h" | "hr" | "hrs" => Hour,
            "m" | "min" | "mins" => Minute,
            "s" | "sec" | "secs" => Second,
            "ms" | "msec" | "msecs" | "msecond" | "mseconds" => Millisecond,
            "us" | "usec" | "usecs" | "usecond" | "useconds" => Microsecond,
            "dec" | "decs" => Decade,
            "c" | "cent" => Century,
            "mil" | "mils" | "millenniums" | "millenium" => Millennium,
            _ => return Self::qualifier(name),
        })
    }

    fn term(unit: Part, n: i64, fraction: f64) -> Result<Self> {
        use Part::*;
        let n = i128::from(n);
        let scaled = |factor: i128| n * factor + (fraction * factor as f64).round() as i128;
        match unit {
            Millennium => Self::new(scaled(12000), 0, 0),
            Century => Self::new(scaled(1200), 0, 0),
            Decade => Self::new(scaled(120), 0, 0),
            Year => Self::new(scaled(12), 0, 0),
            Quarter => Self::new(
                n * 3 + (fraction * 3.) as i128,
                ((fraction * 3.).fract() * 30.).round() as i128,
                0,
            ),
            Month | Week | Day => {
                let (months, days, rest) = match unit {
                    Month => (n, 0, fraction * 30.),
                    Week => (0, n * 7, fraction * 7.),
                    _ => (0, n, fraction),
                };
                Self::new(
                    months,
                    days + rest as i128,
                    (rest.fract() * DAY as f64).round() as i128,
                )
            }
            Hour => Self::new(0, 0, scaled(3600000000)),
            Minute => Self::new(0, 0, scaled(60000000)),
            Second => Self::new(0, 0, scaled(1000000)),
            Millisecond => Self::new(0, 0, scaled(1000)),
            Microsecond => Self::new(0, 0, n),
            _ => Err(INVALID),
        }
    }

    pub(super) fn construct(value: Value, unit: Part) -> Result<Self> {
        if let Some(n) = value.integer() {
            return Self::term(unit, n.try_into().map_err(|_| RANGE)?, 0.);
        }
        let num = match value {
            Value::Text(s) => {
                if let Ok(n) = s.trim().parse::<i64>() {
                    return Self::term(unit, n, 0.);
                }
                s.trim().parse::<f64>().map_err(|_| INVALID)?
            }
            v => v.real()?,
        };
        if !num.is_finite() || num < i64::MIN as f64 || num >= -(i64::MIN as f64) {
            return Err(RANGE);
        }
        let fraction = if matches!(unit, Part::Second | Part::Millisecond) {
            num.fract()
        } else {
            0.
        };
        Self::term(unit, num as i64, fraction)
    }

    pub(crate) fn parse(input: &str) -> Result<Self> {
        let lower = input.to_ascii_lowercase();
        let mut s = lower.strip_prefix('@').unwrap_or(&lower).trim_ascii();
        let mut result = Self::default();
        let mut found = false;
        while !s.is_empty() {
            if found && s == "ago" {
                return result
                    .negate()
                    .map_err(|_| Error::Range("AGO interval value is out of range"));
            }
            let negative = s.starts_with('-');
            s = s.strip_prefix('-').unwrap_or(s);
            let digits = s.bytes().take_while(u8::is_ascii_digit).count();
            let n = s[..digits].parse::<i64>().map_err(|_| INVALID)?;
            s = &s[digits..];
            let sign = if negative { -1 } else { 1 };
            if let Some(clock) = s.strip_prefix(':') {
                if digits > 10
                    || !clock
                        .bytes()
                        .all(|c| c.is_ascii_digit() || matches!(c, b':' | b'.'))
                {
                    return Err(INVALID);
                }
                let clock = match clock.strip_suffix(':') {
                    _ if clock.is_empty() => "00",
                    Some(fields) => fields,
                    _ => clock,
                };
                let rest = parse_time(&format!("00:{clock}"), true).map_err(|_| INVALID)?;
                let us = i128::from(n) * 3600000000 + i128::from(rest);
                let term = Self::new(0, 0, i128::from(sign) * us).map_err(|_| INVALID)?;
                return result.combine(term, 1);
            }
            let mut fraction = 0.;
            if let Some(rest) = s.strip_prefix('.') {
                let len = rest.bytes().take_while(u8::is_ascii_digit).count();
                fraction = s[..=len].parse::<f64>().map_err(|_| INVALID)?;
                s = &rest[len..];
            }
            s = s.trim_ascii_start();
            let len = s.bytes().take_while(u8::is_ascii_alphabetic).count();
            let unit = if !found && s.is_empty() {
                Part::Second
            } else {
                Self::unit(&s[..len]).ok_or(INVALID)?
            };
            let term = Self::term(unit, n * sign, fraction * sign as f64)?;
            result = result.combine(term, 1)?;
            found = true;
            s = s[len..].trim_ascii_start();
        }
        found.then_some(result).ok_or(INVALID)
    }

    pub(super) fn epoch(self, nanos: bool) -> Result<Value> {
        let months = i64::from(self.months)
            .checked_mul(30 * DAY)
            .ok_or(Error::Conversion("Could not convert Month to Microseconds"))?;
        let days = i64::from(self.days)
            .checked_mul(DAY)
            .ok_or(Error::Conversion("Could not convert Day to Microseconds"))?;
        let us = self
            .micros
            .checked_add(months)
            .and_then(|v| v.checked_add(days))
            .ok_or(Error::Conversion(
                "Could not convert Interval to Microseconds",
            ))?;
        let n = if nanos {
            us.checked_mul(1000).ok_or(Error::Conversion(
                "Could not convert Interval to Nanoseconds",
            ))?
        } else {
            us
        };
        Ok(Value::BigInt(n))
    }

    pub(super) fn extract(self, part: Part) -> Result<Value> {
        use Part::*;
        let m = i64::from(self.months);
        let t = self.micros;
        Ok(Value::BigInt(match part {
            Millennium => m / 12000,
            Century => m / 1200,
            Decade => m / 120,
            Year => m / 12,
            Quarter => m % 12 / 3 + 1,
            Month => m % 12,
            Day => self.days.into(),
            Hour => t / SECOND / 3600,
            Minute => t / SECOND / 60 % 60,
            Second => t / SECOND % 60,
            Millisecond => t / 1000 % 60000,
            Microsecond => t % 60000000,
            Epoch => {
                return Ok(Value::Real(
                    ((m / 12) * 31557600 + (m % 12 * 30 + i64::from(self.days)) * 86400) as f64
                        + t as f64 / 1e6,
                ));
            }
            _ => return Err("unsupported interval part".into()),
        }))
    }

    pub(crate) fn series_direction(self) -> Result<Ordering> {
        let fields = [i64::from(self.months), i64::from(self.days), self.micros];
        match (fields.iter().any(|&n| n > 0), fields.iter().any(|&n| n < 0)) {
            (true, true) => Err("mixed-sign interval step".into()),
            (true, false) => Ok(Ordering::Greater),
            (false, true) => Ok(Ordering::Less),
            _ => Ok(Ordering::Equal),
        }
    }

    pub(crate) fn shift(self, ts: Timestamp) -> Result<Timestamp> {
        let date = ts.date();
        if !date.finite() {
            return Ok(ts);
        }
        let (y, m, d) = civil(date.0.into());
        let month = m - 1 + i64::from(self.months);
        let y = y + month.div_euclid(12);
        let m = month.rem_euclid(12) + 1;
        let last = days(y + m / 12, m % 12 + 1, 1) - 1;
        let day = days(y, m, d).min(last) + i64::from(self.days);
        let us = i128::from(day) * DAY_US + i128::from(ts.clock()) + i128::from(self.micros);
        let n = i64::try_from(us).map_err(|_| super::TS_RANGE)?;
        if n.unsigned_abs() == i64::MAX as u64 {
            return Err(super::TS_RANGE);
        }
        Ok(Timestamp(n))
    }

    fn scale(self, value: &Value, divide: bool) -> Result<Value> {
        if !divide && let Some(n) = value.integer() {
            let n = i128::from(i64::try_from(n).map_err(|_| RANGE)?);
            return Self::new(
                i128::from(self.months) * n,
                i128::from(self.days) * n,
                i128::from(self.micros) * n,
            )
            .map(Value::Interval);
        }
        let factor = value.real()?;
        if divide && factor == 0. {
            return Err(Error::DivisionByZero);
        }
        let factor = if divide { factor.recip() } else { factor };
        let scale = |n: f64| n * factor;
        let m = scale(self.months.into());
        let d = scale(self.days.into());
        let range = i32::MIN as f64..=i32::MAX as f64;
        if !range.contains(&m) || !range.contains(&d) {
            return Err(RANGE);
        }
        // Cascade fractional months and days down, never convert whole hours back into days.
        let round = |x: f64| (x * 1e6).round_ties_even() / 1e6;
        let extra = round(m.fract() * 30.);
        let secs = round((d.fract() + extra.fract()) * 86400.);
        let us = (scale(self.micros as f64) + secs % 86400. * 1e6).round_ties_even();
        Self::new(
            m as i128,
            d as i128 + extra as i128 + (secs / 86400.) as i128,
            us as i128,
        )
        .map(Value::Interval)
    }

    pub(super) fn binary(l: &Value, op: &Token, r: &Value) -> Result<Value> {
        use Value::Interval as Span;
        let subtract = *op == Token::Minus;
        match (l, r) {
            (Span(a), Span(b)) => a.combine(*b, if subtract { -1 } else { 1 }).map(Span),
            (Span(i), v) | (v, Span(i)) if v.ty().temporal() => {
                let delta = if subtract { i.negate()? } else { *i };
                delta.shift(v.as_timestamp()?).map(Value::Timestamp)
            }
            (Span(i), n) | (n, Span(i)) => i.scale(n, *op == Token::Div).map_err(|err| match err {
                Error::Range(_) if *op == Token::Div => {
                    Error::Range("Overflow in INTERVAL division")
                }
                Error::Range(_) => Error::Range("Overflow in multiplication of INTERVAL"),
                _ => err,
            }),
            _ => {
                let (a, b) = (l.as_timestamp()?, r.as_timestamp()?);
                if !a.date().finite() || !b.date().finite() {
                    return Err("Cannot subtract infinite timestamps".into());
                }
                let delta = i128::from(a.0) - i128::from(b.0);
                Self::new(0, delta / DAY_US, delta % DAY_US).map(Span)
            }
        }
    }
}

impl PartialEq for Interval {
    fn eq(&self, r: &Self) -> bool {
        self.key() == r.key()
    }
}
impl Eq for Interval {}
impl PartialOrd for Interval {
    fn partial_cmp(&self, r: &Self) -> Option<Ordering> {
        Some(self.cmp(r))
    }
}
impl Ord for Interval {
    fn cmp(&self, r: &Self) -> Ordering {
        self.key().cmp(&r.key())
    }
}
impl Hash for Interval {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state)
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut sep = "";
        for (n, name) in [
            (self.months / 12, "year"),
            (self.months % 12, "month"),
            (self.days, "day"),
        ] {
            if n != 0 {
                write!(
                    f,
                    "{sep}{n} {name}{}",
                    if n.unsigned_abs() == 1 { "" } else { "s" }
                )?;
                sep = " ";
            }
        }
        if self.micros != 0 || sep.is_empty() {
            let us = self.micros.unsigned_abs();
            let s = us / 1000000;
            let sign = if self.micros < 0 { "-" } else { "" };
            write!(
                f,
                "{sep}{sign}{:02}:{:02}:{:02}",
                s / 3600,
                s / 60 % 60,
                s % 60
            )?;
            let frac = us % 1000000;
            if frac != 0 {
                write!(f, ".{}", format!("{frac:06}").trim_end_matches('0'))?;
            }
        }
        Ok(())
    }
}

impl Parser {
    pub(super) fn interval_expr(&mut self, depth: u8) -> Result<Option<Expr>> {
        let [Token::Word(w), next, ..] = self.tokens.as_slice() else {
            return Ok(None);
        };
        if w.quote_style.is_some() {
            return Ok(None);
        }
        let name = w.value.to_ascii_lowercase();
        let (arg, unit) = if name == "interval"
            && matches!(
                next,
                Token::Number(..) | Token::SingleQuotedString(_) | Token::LParen
            ) {
            self.tokens.next();
            let arg = match self.tokens.next() {
                Some(Token::SingleQuotedString(s)) => Expr::Literal(Value::Text(s)),
                Some(Token::Number(n, false)) => Expr::Literal(Value::number(&n)?),
                Some(Token::LParen) => {
                    let x = self.expr(0, depth + 1)?;
                    self.expect(Token::RParen)?;
                    x
                }
                _ => return Err("expected interval value".into()),
            };
            if let Token::Word(word) = self.peek()
                && word.quote_style.is_none()
                && let Some(unit) = Interval::qualifier(&word.value.to_ascii_lowercase())
            {
                self.tokens.next();
                (arg, unit)
            } else if matches!(arg, Expr::Literal(Value::Text(_))) {
                return Ok(Some(Expr::Cast(Box::new(arg), Type::Interval, false)));
            } else {
                return Err("expected interval unit".into());
            }
        } else if *next == Token::LParen
            && let Some(unit) = name
                .strip_prefix("to_")
                .filter(|s| s.ends_with('s'))
                .and_then(Interval::unit)
        {
            self.tokens.next();
            self.tokens.next();
            let x = self.expr(0, depth + 1)?;
            self.expect(Token::RParen)?;
            (x, unit)
        } else {
            return Ok(None);
        };
        Ok(Some(Expr::Calendar(Calendar::Construct(unit), vec![arg])))
    }
}

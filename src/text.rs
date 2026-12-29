use super::{Error, Expr, Parser, Result, Token, Type, Value};
use Unit::{Character, Grapheme};
use unicode_segmentation::UnicodeSegmentation;

const MAX_BYTES: usize = 16 * 1024 * 1024;

fn integer(value: &Value) -> Result<i64> {
    value
        .integer()
        .and_then(|n| n.try_into().ok())
        .ok_or_else(|| "expected signed integer index".into())
}

impl Unit {
    fn count(self, s: &str) -> i64 {
        (match self {
            Character => s.chars().count(),
            Grapheme => s.graphemes(true).count(),
        }) as i64
    }

    fn slice(self, s: &str, start: i64, end: i64) -> String {
        let start = start.max(0) as usize;
        let n = (end.max(0) as usize).saturating_sub(start);
        if n == 0 {
            return String::new();
        }
        match self {
            Character => s.chars().skip(start).take(n).collect(),
            Grapheme => s.graphemes(true).skip(start).take(n).collect(),
        }
    }

    pub(super) fn substring(self, s: &str, offset: i64, length: Option<i64>) -> Result<String> {
        const MAX: i64 = u32::MAX as i64;
        const MIN: i64 = -MAX - 1;
        let length = length.unwrap_or(MAX);
        if offset < MIN {
            return Err(Error::Range(
                "Substring offset outside of supported range (< -4294967296)",
            ));
        }
        if offset > MAX {
            return Err(Error::Range(
                "Substring offset outside of supported range (> 4294967295)",
            ));
        }
        if length < MIN {
            return Err(Error::Range(
                "Substring length outside of supported range (< -4294967296)",
            ));
        }
        if length > MAX {
            return Err(Error::Range(
                "Substring length outside of supported range (> 4294967295)",
            ));
        }
        // Offset zero is one character before the input. Clip only after
        // constructing the window, since either endpoint can be outside it.
        let anchor = if offset < 0 {
            self.count(s) + offset
        } else {
            offset - 1
        };
        let other = anchor + length;
        Ok(self.slice(s, anchor.min(other), anchor.max(other)))
    }
}

pub(super) fn string_slice(s: &str, start: i64, end: i64) -> String {
    let len = s.chars().count() as i64;
    let start = if start < 0 { len + start } else { start - 1 };
    let end = if end < 0 { len + 1 + end } else { end };
    Character.slice(s, start, end)
}

fn pad(s: &str, width: usize, fill: &str, left: bool) -> Result<String> {
    let len = s.chars().count();
    if width <= len {
        return Ok(s.chars().take(width).collect());
    }
    if fill.is_empty() {
        return Err(if left {
            "Insufficient padding in LPAD"
        } else {
            "Insufficient padding in RPAD"
        }
        .into());
    }
    let missing = width - len;
    let unit = fill.chars().count();
    let repeats = missing / unit;
    let tail = &fill[..fill.char_indices().nth(missing % unit).unwrap().0];
    let bytes = s.len() as u64 + tail.len() as u64 + repeats as u64 * fill.len() as u64;
    if bytes > u32::MAX as u64 {
        return Err(Error::Range("Result exceeds maximum supported string size"));
    }
    if bytes > MAX_BYTES as u64 {
        return Err("padding result too large".into());
    }
    let mut out = String::with_capacity(bytes as usize);
    if !left {
        out.push_str(s);
    }
    for _ in 0..repeats {
        out.push_str(fill);
    }
    out.push_str(tail);
    if left {
        out.push_str(s);
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Unit {
    Character,
    Grapheme,
}

impl Parser {
    pub(super) fn text_call(&mut self, function: TextFn, depth: u8) -> Result<Expr> {
        let mut args = vec![];
        if !self.eat(Token::RParen) {
            args.push(self.expr(0, depth)?);
            if matches!(function, TextFn::Substring(Character)) && self.keyword("from") {
                args.push(self.expr(0, depth)?);
                if self.keyword("for") {
                    args.push(self.expr(0, depth)?);
                }
            } else if matches!(function, TextFn::Substring(Character)) && self.keyword("for") {
                args.push(Expr::Literal(Value::Int(1)));
                args.push(self.expr(0, depth)?);
            } else {
                while self.eat(Token::Comma) {
                    let arg = self.expr(0, depth)?;
                    args.push(match (function, arg) {
                        (TextFn::Repeat, literal @ Expr::Literal(Value::Text(_))) => {
                            Expr::Cast(Box::new(literal), Type::BigInt, false)
                        }
                        (_, arg) => arg,
                    });
                }
            }
            self.expect(Token::RParen)?;
        }
        self.invalid_text_arity |= function.check_arity(args.len()).is_err();
        Ok(Expr::TextCall(function, args))
    }
}

impl Expr {
    pub(super) fn can_fold_text_null(&self) -> bool {
        matches!(self, Self::TextCall(function, args) if function.ty() != Type::BigInt && args.iter().any(|arg| match arg {
            Self::Literal(Value::Null) => true,
            Self::Cast(inner, ..) => matches!(**inner, Self::Literal(Value::Null)),
            _ => false,
        }))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum TextFn {
    Prefix,
    Suffix,
    Contains,
    Instr,
    Length,
    GraphemeLength,
    ByteLength,
    Left(Unit),
    Right(Unit),
    Substring(Unit),
    LPad,
    RPad,
    Reverse,
    Chr,
    Ascii,
    BitLength,
    Upper,
    Lower,
    Repeat,
    Replace,
    Concat,
}

impl TextFn {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "prefix" | "starts_with" => Self::Prefix,
            "suffix" | "ends_with" => Self::Suffix,
            "contains" => Self::Contains,
            "instr" | "strpos" => Self::Instr,
            "length" | "len" | "char_length" | "character_length" => Self::Length,
            "bit_length" => Self::BitLength,
            "length_grapheme" => Self::GraphemeLength,
            "strlen" => Self::ByteLength,
            "left" => Self::Left(Character),
            "right" => Self::Right(Character),
            "left_grapheme" => Self::Left(Grapheme),
            "right_grapheme" => Self::Right(Grapheme),
            "substr" | "substring" => Self::Substring(Character),
            "substring_grapheme" => Self::Substring(Grapheme),
            "lpad" => Self::LPad,
            "rpad" => Self::RPad,
            "reverse" => Self::Reverse,
            "chr" => Self::Chr,
            "ascii" => Self::Ascii,
            "upper" | "ucase" => Self::Upper,
            "lower" | "lcase" => Self::Lower,
            "repeat" => Self::Repeat,
            "replace" => Self::Replace,
            _ => return None,
        })
    }

    pub fn check_arity(self, n: usize) -> Result<()> {
        let valid = match self {
            Self::Length
            | Self::BitLength
            | Self::Upper
            | Self::Lower
            | Self::GraphemeLength
            | Self::ByteLength
            | Self::Reverse
            | Self::Chr
            | Self::Ascii => n == 1,
            Self::Replace | Self::LPad | Self::RPad => n == 3,
            Self::Substring(_) => matches!(n, 2 | 3),
            _ => n == 2,
        };
        if valid {
            Ok(())
        } else {
            Err(Error::NoMatchingFunction)
        }
    }

    pub fn ty(self) -> Type {
        match self {
            Self::Prefix | Self::Suffix | Self::Contains => Type::Bool,
            Self::Instr
            | Self::Length
            | Self::BitLength
            | Self::GraphemeLength
            | Self::ByteLength => Type::BigInt,
            Self::Ascii => Type::Int,
            _ => Type::Text,
        }
    }

    pub fn check_type(self, i: usize, ty: Type) -> Result<()> {
        let valid = match (self, i) {
            (Self::Repeat, 1) => ty.integer() && ty != Type::HugeInt,
            (Self::Chr, 0) | (Self::LPad | Self::RPad, 1) => matches!(
                ty,
                Type::TinyInt | Type::SmallInt | Type::Int | Type::UTinyInt | Type::USmallInt
            ),
            (Self::Left(_) | Self::Right(_) | Self::Substring(_), 1..) => {
                ty.integer() && !matches!(ty, Type::HugeInt | Type::UBigInt | Type::UHugeInt)
            }
            _ => ty == Type::Text,
        };
        if valid || ty == Type::Null {
            Ok(())
        } else if matches!(self, Self::Left(_) | Self::Right(_) | Self::Substring(_))
            && i > 0
            && ty.integer()
        {
            Err(Error::NoMatchingFunction)
        } else {
            Err(format!("invalid argument {} to {self:?}", i + 1).into())
        }
    }

    pub fn eval(self, args: &[Expr], row: &[Value]) -> Result<Value> {
        use Value::{BigInt, Bool, Null, Text};
        if matches!(self, Self::Length | Self::BitLength) {
            let value = match &args[0] {
                Expr::Slot(i) => &row[*i],
                Expr::Literal(v) => v,
                arg => &arg.eval(row)?,
            };
            return match value {
                Null => Ok(Null),
                Text(s) if matches!(self, Self::Length) => Ok(BigInt(s.chars().count() as i64)),
                Text(s) => Ok(BigInt(s.len() as i64 * 8)),
                _ => Err(format!("invalid arguments to {self:?}").into()),
            };
        }
        let mut values = [Null, Null, Null];
        for (i, arg) in args.iter().enumerate() {
            values[i] = arg.eval(row)?;
            if values[i] == Null {
                return Ok(Null);
            }
        }
        Ok(match (self, values) {
            (Self::GraphemeLength, [Text(s), ..]) => BigInt(s.graphemes(true).count() as i64),
            (Self::ByteLength, [Text(s), ..]) => BigInt(s.len() as i64),
            (Self::Ascii, [Text(s), ..]) => Value::Int(s.chars().next().map_or(0, |c| c as i32)),
            (Self::Chr, [n, ..]) => Text(
                n.integer()
                    .and_then(|n| u32::try_from(n).ok())
                    .and_then(char::from_u32)
                    .ok_or(Error::InvalidCodepoint)?
                    .to_string(),
            ),
            (Self::Reverse, [Text(s), ..]) => Text(if s.is_ascii() {
                s.chars().rev().collect()
            } else {
                // Segment forward: Indic conjunct boundaries depend on left context.
                let mut bytes = vec![0; s.len()];
                let mut end = s.len();
                for cluster in s.graphemes(true) {
                    bytes[end - cluster.len()..end].copy_from_slice(cluster.as_bytes());
                    end -= cluster.len();
                }
                String::from_utf8(bytes).expect("copied complete graphemes")
            }),
            (Self::Left(unit) | Self::Right(unit), [Text(s), n, _]) => {
                let len = unit.count(&s);
                let n = integer(&n)?;
                let take = if n < 0 { len.saturating_add(n) } else { n }.clamp(0, len);
                Text(if matches!(self, Self::Left(_)) {
                    unit.slice(&s, 0, take)
                } else {
                    unit.slice(&s, len - take, len)
                })
            }
            (Self::Substring(unit), [Text(s), offset, length]) => {
                let length = if args.len() == 3 {
                    Some(integer(&length)?)
                } else {
                    None
                };
                Text(unit.substring(&s, integer(&offset)?, length)?)
            }
            (Self::LPad | Self::RPad, [Text(s), n, Text(fill)]) => Text(pad(
                &s,
                integer(&n)?.max(0) as usize,
                &fill,
                matches!(self, Self::LPad),
            )?),
            (Self::Length, [Text(s), ..]) => BigInt(s.chars().count() as i64),
            (Self::BitLength, [Text(s), ..]) => BigInt(s.len() as i64 * 8),
            (Self::Upper, [Text(s), ..]) => Text(s.to_uppercase()),
            (Self::Lower, [Text(s), ..]) => Text(s.to_lowercase()),
            (Self::Repeat, [Text(s), count, _]) => {
                let n = count
                    .integer()
                    .ok_or("expected integer repeat count")?
                    .max(0);
                if s.is_empty() {
                    return Ok(Text(s));
                }
                if n > (MAX_BYTES / s.len()) as i128 {
                    return Err("repeat result too large".into());
                }
                Text(s.repeat(n as usize))
            }
            (Self::Prefix, [Text(s), Text(pattern), _]) => Bool(s.starts_with(&pattern)),
            (Self::Suffix, [Text(s), Text(pattern), _]) => Bool(s.ends_with(&pattern)),
            (Self::Contains, [Text(s), Text(pattern), _]) => Bool(s.contains(&pattern)),
            (Self::Instr, [Text(s), Text(pattern), _]) => BigInt(
                s.find(&pattern)
                    .map_or(0, |i| s[..i].chars().count() as i64 + 1),
            ),
            (Self::Concat, [Text(mut s), Text(pattern), _]) => {
                if s.len() + pattern.len() > MAX_BYTES {
                    return Err("concatenation result too large".into());
                }
                s.push_str(&pattern);
                Text(s)
            }
            (Self::Replace, [Text(s), Text(pattern), Text(replacement)]) => {
                if pattern.is_empty() {
                    return Ok(Text(s));
                }
                if replacement.len() > pattern.len() {
                    let growth = replacement.len() - pattern.len();
                    if s.matches(&pattern).count() > MAX_BYTES.saturating_sub(s.len()) / growth {
                        return Err("replace result too large".into());
                    }
                }
                Text(s.replace(&pattern, &replacement))
            }
            _ => return Err(format!("invalid arguments to {self:?}").into()),
        })
    }
}

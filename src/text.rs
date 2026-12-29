use super::{Expr, Result, Type, Value};

const MAX_BYTES: usize = 16 * 1024 * 1024;

impl Expr {
    pub(super) fn can_fold_text_null(&self) -> bool {
        matches!(self, Self::TextCall(function, args) if function.ty() != Type::BigInt && args.iter().any(|arg| match arg {
            Self::Literal(Value::Null) => true,
            Self::Cast(inner, _) => matches!(**inner, Self::Literal(Value::Null)),
            _ => false,
        }))
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Md5Format {
    Hex,
    Number,
    Upper,
    Lower,
}

impl Md5Format {
    pub fn name(self) -> &'static str {
        match self {
            Self::Hex => "md5",
            Self::Number => "md5_number",
            Self::Upper => "md5_number_upper",
            Self::Lower => "md5_number_lower",
        }
    }

    fn digest(self, bytes: &[u8]) -> Value {
        let digest = md5::compute(bytes);
        // DuckDB names the first eight digest bytes "upper", but reads them
        // as the least significant half of the little-endian number.
        let number = u128::from_le_bytes(digest.0);
        match self {
            Self::Hex => Value::Text(format!("{digest:x}")),
            Self::Number => Value::UHugeInt(number),
            Self::Upper => Value::UBigInt(number as u64),
            Self::Lower => Value::UBigInt((number >> 64) as u64),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum TextFn {
    Md5(Md5Format),
    Prefix,
    Suffix,
    Contains,
    Instr,
    Length,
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
            "md5" => Self::Md5(Md5Format::Hex),
            "md5_number" => Self::Md5(Md5Format::Number),
            "md5_number_upper" => Self::Md5(Md5Format::Upper),
            "md5_number_lower" => Self::Md5(Md5Format::Lower),
            "prefix" | "starts_with" => Self::Prefix,
            "suffix" | "ends_with" => Self::Suffix,
            "contains" => Self::Contains,
            "instr" | "strpos" => Self::Instr,
            "length" | "len" | "char_length" | "character_length" => Self::Length,
            "bit_length" => Self::BitLength,
            "upper" | "ucase" => Self::Upper,
            "lower" | "lcase" => Self::Lower,
            "repeat" => Self::Repeat,
            "replace" => Self::Replace,
            _ => return None,
        })
    }

    pub fn arity(self) -> usize {
        match self {
            Self::Md5(_) | Self::Length | Self::BitLength | Self::Upper | Self::Lower => 1,
            Self::Replace => 3,
            _ => 2,
        }
    }

    pub fn ty(self) -> Type {
        match self {
            Self::Md5(Md5Format::Number) => Type::UHugeInt,
            Self::Md5(Md5Format::Upper | Md5Format::Lower) => Type::UBigInt,
            Self::Prefix | Self::Suffix | Self::Contains => Type::Bool,
            Self::Instr | Self::Length | Self::BitLength => Type::BigInt,
            _ => Type::Text,
        }
    }

    pub fn check_type(self, i: usize, ty: Type) -> Result<()> {
        let valid = if matches!(self, Self::Concat) {
            true
        } else if matches!(self, Self::Md5(_)) {
            matches!(ty, Type::Text | Type::Blob)
        } else if matches!(self, Self::Repeat) && i == 1 {
            ty.integer() && ty != Type::HugeInt
        } else {
            ty == Type::Text
        };
        if valid || ty == Type::Null {
            Ok(())
        } else {
            Err(format!("invalid argument {} to {self:?}", i + 1).into())
        }
    }

    pub fn eval(self, args: &[Expr], row: &[Value]) -> Result<Value> {
        use Value::{BigInt, Bool, Null, Text};
        if matches!(self, Self::Md5(_) | Self::Length | Self::BitLength) {
            let value = match &args[0] {
                Expr::Slot(i) => &row[*i],
                Expr::Literal(v) => v,
                arg => &arg.eval(row)?,
            };
            return match (self, value) {
                (_, Null) => Ok(Null),
                (Self::Md5(format), Text(s)) => Ok(format.digest(s.as_bytes())),
                (Self::Md5(format), Value::Blob(bytes)) => Ok(format.digest(bytes)),
                (Self::Length, Text(s)) => Ok(BigInt(s.chars().count() as i64)),
                (Self::BitLength, Text(s)) => Ok(BigInt(s.len() as i64 * 8)),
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
            (Self::Concat, [Value::Blob(a), Value::Blob(b), _]) => {
                if a.len() + b.len() > MAX_BYTES {
                    return Err("concatenation result too large".into());
                }
                Value::Blob([a, b].concat().into())
            }
            (Self::Concat, [a, b, _]) => Text(format!("{a}{b}")),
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

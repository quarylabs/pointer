use super::{Expr, Result, Type, Value};

const MAX_BYTES: usize = 16 * 1024 * 1024;

fn overlay(mut s: String, replacement: &str, start: i64, count: i64) -> Result<String> {
    let count = if count < 0 {
        replacement.chars().count() as i64
    } else {
        count
    };
    // Compute the end before clamping: FROM 0 FOR 2 removes just one character.
    let boundary = |pos: i64| {
        let index = (pos.max(1) - 1).min(s.len() as i64) as usize;
        s.char_indices().nth(index).map_or(s.len(), |(i, _)| i)
    };
    let from = boundary(start);
    let to = boundary(start.saturating_add(count));
    if s.len() - (to - from) + replacement.len() > MAX_BYTES {
        return Err("overlay result too large".into());
    }
    s.replace_range(from..to, replacement);
    Ok(s)
}

impl Expr {
    fn text_arg<'a>(&'a self, row: &'a [Value], tmp: &'a mut Value) -> Result<Option<&'a str>> {
        let value = match self {
            Self::Slot(i) => &row[*i],
            Self::Literal(v) => v,
            _ => {
                *tmp = self.eval(row)?;
                tmp
            }
        };
        match value {
            Value::Null => Ok(None),
            Value::Text(s) => Ok(Some(s)),
            _ => Err("expected text".into()),
        }
    }

    pub(super) fn can_fold_text_null(&self) -> bool {
        matches!(self, Self::TextCall(function, args) if function.ty() != Type::BigInt && args.iter().any(|arg| match arg {
            Self::Literal(Value::Null) => true,
            Self::Cast(inner, _) => matches!(**inner, Self::Literal(Value::Null)),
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
    BitLength,
    Upper,
    Lower,
    Repeat,
    Replace,
    Overlay,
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
            "upper" | "ucase" => Self::Upper,
            "lower" | "lcase" => Self::Lower,
            "repeat" => Self::Repeat,
            "replace" => Self::Replace,
            "overlay" => Self::Overlay,
            _ => return None,
        })
    }

    pub fn min_arity(self) -> usize {
        match self {
            Self::Length | Self::BitLength | Self::Upper | Self::Lower => 1,
            Self::Replace | Self::Overlay => 3,
            _ => 2,
        }
    }

    pub fn ty(self) -> Type {
        match self {
            Self::Prefix | Self::Suffix | Self::Contains => Type::Bool,
            Self::Instr | Self::Length | Self::BitLength => Type::BigInt,
            _ => Type::Text,
        }
    }

    pub fn bigint_arg(self, i: usize) -> bool {
        matches!((self, i), (Self::Repeat, 1) | (Self::Overlay, 2 | 3))
    }

    pub fn check_type(self, i: usize, ty: Type) -> Result<()> {
        let valid = if self.bigint_arg(i) {
            ty.integer() && ty != Type::HugeInt
        } else {
            ty == Type::Text
        };
        if valid || ty == Type::Null {
            Ok(())
        } else {
            Err(format!("invalid argument {} to {self:?}", i + 1))
        }
    }

    pub fn eval(self, args: &[Expr], row: &[Value]) -> Result<Value> {
        use Value::{BigInt, Bool, Null, Text};
        if matches!(self, Self::Length | Self::BitLength | Self::Replace) {
            let mut input = Null;
            let Some(s) = args[0].text_arg(row, &mut input)? else {
                return Ok(Null);
            };
            if matches!(self, Self::Length) {
                return Ok(BigInt(s.chars().count() as i64));
            }
            if matches!(self, Self::BitLength) {
                return Ok(BigInt(s.len() as i64 * 8));
            }
            let (mut needle, mut replacement) = (Null, Null);
            let Some(pattern) = args[1].text_arg(row, &mut needle)? else {
                return Ok(Null);
            };
            let Some(replacement) = args[2].text_arg(row, &mut replacement)? else {
                return Ok(Null);
            };
            if pattern.is_empty() {
                return Ok(Text(s.to_owned()));
            }
            if replacement.is_empty()
                && let Some(rest) = s.strip_prefix(pattern)
                && rest.len() < pattern.len()
            {
                return Ok(Text(rest.to_owned()));
            }
            if replacement.len() > pattern.len() {
                let growth = replacement.len() - pattern.len();
                if s.matches(pattern).count() > MAX_BYTES.saturating_sub(s.len()) / growth {
                    return Err("replace result too large".into());
                }
            }
            return Ok(Text(s.replace(pattern, replacement)));
        }
        let mut values = [Null, Null, Null];
        for (value, arg) in values.iter_mut().zip(args) {
            *value = arg.eval(row)?;
            if *value == Null {
                return Ok(Null);
            }
        }
        Ok(match (self, values) {
            (Self::Overlay, [Text(s), Text(replacement), start]) => {
                let index = |v: Value| {
                    v.integer()
                        .and_then(|n| i64::try_from(n).ok())
                        .ok_or("expected BIGINT")
                };
                let count = match args.get(3) {
                    None => -1,
                    Some(arg) => match arg.eval(row)? {
                        Null => return Ok(Null),
                        value => index(value)?,
                    },
                };
                Text(overlay(s, &replacement, index(start)?, count)?)
            }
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
            _ => return Err(format!("invalid arguments to {self:?}")),
        })
    }
}

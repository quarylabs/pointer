use super::{Expr, Result, Type, Value};

const MAX_BYTES: usize = 16 * 1024 * 1024;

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
    Trim,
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
            "upper" | "ucase" => Self::Upper,
            "lower" | "lcase" => Self::Lower,
            "trim" => Self::Trim,
            "repeat" => Self::Repeat,
            "replace" => Self::Replace,
            _ => return None,
        })
    }

    pub fn arity(self) -> usize {
        match self {
            Self::Length | Self::BitLength | Self::Upper | Self::Lower | Self::Trim => 1,
            Self::Replace => 3,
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

    pub fn check_type(self, i: usize, ty: Type) -> Result<()> {
        let valid = if matches!(self, Self::Repeat) && i == 1 {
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
        for (i, arg) in args.iter().enumerate() {
            values[i] = arg.eval(row)?;
            if values[i] == Null {
                return Ok(Null);
            }
        }
        Ok(match (self, values) {
            (Self::Upper, [Text(s), ..]) => Text(s.to_uppercase()),
            (Self::Lower, [Text(s), ..]) => Text(s.to_lowercase()),
            // DuckDB trims Unicode space separators (Zs), not tabs or newlines.
            (Self::Trim, [Text(s), ..]) => Text(
                s.trim_matches(|c| {
                    matches!(
                        c,
                        ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                            ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
                    )
                })
                .to_owned(),
            ),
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

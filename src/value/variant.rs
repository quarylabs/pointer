use super::{Error, Result, Type, Value};
use std::{cmp::Ordering, sync::Arc};

impl Value {
    pub(super) fn check_variant(&self, depth: usize) -> Result<()> {
        if depth > 64 {
            return Err(Error::Conversion("VARIANT too deep"));
        }
        match self {
            Self::Map(map) => {
                for (key, value) in &map.entries {
                    key.check_variant(depth + 2)?;
                    value.check_variant(depth + 2)?;
                }
            }
            Self::Struct(s) => {
                for (_, v) in s.fields() {
                    v.check_variant(depth + 1)?;
                }
            }
            Self::List(l) => {
                for v in &l.values {
                    v.check_variant(depth + 1)?;
                }
            }
            Self::Variant(v) => v.check_variant(depth)?,
            _ => (),
        }
        Ok(())
    }

    pub(super) fn variant_payload(self) -> Result<Self> {
        match self {
            Self::Map(_) => {
                let ty = crate::maps::bind(crate::ListFn::MapEntries, &[self.ty()])?;
                crate::maps::entries(ty, self)?.variant_payload()
            }
            Self::Struct(s) => Arc::unwrap_or_clone(s).variant_object(),
            Self::List(l) => {
                crate::List::build(Type::Variant.list(), Arc::unwrap_or_clone(l).values)
            }
            scalar => Ok(scalar),
        }
    }

    // A failing nested conversion invalidates the whole VARIANT, not just a child.
    pub(super) fn cast_payload(self, t: Type) -> Result<Self> {
        let invalid = Error::Conversion("cannot convert VARIANT");
        match (self, t) {
            (Self::Text(s), Type::Bool) => match s.to_ascii_lowercase().as_str() {
                "true" | "t" | "1" | "yes" | "y" | "on" => Ok(Self::Bool(true)),
                "false" | "f" | "0" | "no" | "n" | "off" => Ok(Self::Bool(false)),
                _ => Err(invalid),
            },
            (Self::Bool(b), ty) if ty.integer() || matches!(ty, Type::Float | Type::Double) => {
                Self::Int(i32::from(b)).cast(ty)
            }
            (v, Type::Bool) if v.ty().integer() || matches!(v, Self::Float(_) | Self::Real(_)) => {
                Ok(Self::Bool(v.real()? != 0.0))
            }
            (list @ Self::List(_), ty @ Type::Map(_)) => {
                // MAP payloads are arrays of objects. Cast the entire array strictly
                // before constructing the map, even for an outer TRY_CAST.
                let entries =
                    crate::maps::bind(crate::ListFn::MapEntries, std::slice::from_ref(&ty))?;
                let entries = list.cast_payload(entries)?;
                crate::maps::construct_with_key_error(ty, vec![entries], Error::Conversion)
            }
            (Self::List(l), Type::Struct(schema)) => {
                crate::structs::Struct::variant_tuple(schema, Arc::unwrap_or_clone(l).values)
                    .map_err(|_| invalid)
            }
            (Self::Struct(s), Type::Struct(schema)) => Arc::unwrap_or_clone(s)
                .convert(schema, false)
                .map_err(|_| invalid),
            (Self::List(l), ty @ Type::List(_)) => {
                crate::List::build(ty, Arc::unwrap_or_clone(l).values)
            }
            (Self::Text(s), ty @ Type::List(_)) => parse_list(&s, ty),
            (Self::Text(s), Type::Struct(_)) if s.trim_start().starts_with('{') => {
                Err("unsupported string to struct".into())
            }
            (_, Type::Struct(_) | Type::List(_)) => Err(invalid),
            (Self::Text(s), ty) if ty.integer() => {
                let text = s.trim_start();
                let radix = match text.as_bytes() {
                    [b'0', b'x' | b'X', ..] => 16,
                    [b'0', b'b' | b'B', ..] => 2,
                    [b'+' | b'-', b'0', b'x' | b'X' | b'b' | b'B', ..] => {
                        return Err(Error::InvalidNumericText);
                    }
                    _ => {
                        for (i, _) in text.match_indices('_') {
                            if !text[..i].ends_with(|c: char| c.is_ascii_digit())
                                || !text[i + 1..].starts_with(|c: char| c.is_ascii_digit())
                            {
                                return Err(Error::InvalidNumericText);
                            }
                        }
                        return Self::Text(s.replace('_', "")).cast(ty);
                    }
                };
                let digits = &text[2..];
                if digits
                    .split('_')
                    .any(|part| part.is_empty() || !part.chars().all(|c| c.is_digit(radix)))
                {
                    return Err(Error::InvalidNumericText);
                }
                let n = u128::from_str_radix(&digits.replace('_', ""), radix)
                    .map_err(|_| Error::InvalidNumericText)?;
                Self::UHugeInt(n).cast(ty)
            }
            (v, ty) => v.cast(ty).map_err(|_| invalid),
        }
    }

    fn payload(&self) -> &Self {
        if let Self::Variant(v) = self { v } else { self }
    }

    pub(crate) fn variant_type(&self) -> Result<String> {
        let v = self.payload();
        Ok(match v {
            Self::Null => "VARIANT_NULL".into(),
            Self::Bool(true) => "BOOL_TRUE".into(),
            Self::Bool(false) => "BOOL_FALSE".into(),
            Self::Timestamp(_) => "TIMESTAMP_MICROS".into(),
            Self::Decimal(d) => format!("DECIMAL({}, {})", d.width, d.scale),
            Self::List(l) => format!("ARRAY({})", l.values.len()),
            Self::Struct(s) => format!(
                "OBJECT({})",
                s.fields()
                    .filter_map(|(k, _)| k)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            _ if v.ty().integer() => v.ty().storage_name().into(),
            _ => v.ty().sql_name()?,
        })
    }

    pub(crate) fn variant_extract(&self, key: Self) -> Result<Self> {
        let child = match (self.payload(), key) {
            (Self::Struct(s), Self::Text(name)) => {
                s.fields().find(|(k, _)| *k == Some(&name)).map(|(_, v)| v)
            }
            (Self::List(l), n) if n.ty().integer() => {
                let Self::UInt(i) = n.cast(Type::UInt)? else {
                    unreachable!()
                };
                l.values
                    .get(i.checked_sub(1).ok_or("VARIANT indexes are one-based")? as usize)
            }
            _ => None,
        };
        child.cloned().unwrap_or(Self::Null).cast(Type::Variant)
    }

    fn variant_rank(&self) -> u8 {
        match self {
            Self::Null => 11,
            Self::Bool(_) => 1,
            Self::Float(_) | Self::Real(_) => 3,
            Self::Text(_) => 4,
            Self::Date(_) => 5,
            Self::Timestamp(_) => 6,
            Self::List(_) => 9,
            Self::Struct(_) => 10,
            _ => 2,
        }
    }

    pub(super) fn variant_compare(&self, other: &Self) -> Result<Ordering> {
        let (a, b) = (self.payload(), other.payload());
        let rank = a.variant_rank().cmp(&b.variant_rank());
        if !rank.is_eq() {
            return Ok(rank);
        }
        match (a, b) {
            (Self::Null, Self::Null) => Ok(Ordering::Equal),
            (Self::List(x), Self::List(y)) => {
                for (l, r) in x.values.iter().zip(&y.values) {
                    let ord = l.variant_compare(r)?;
                    if !ord.is_eq() {
                        return Ok(ord);
                    }
                }
                Ok(x.values.len().cmp(&y.values.len()))
            }
            (Self::Struct(x), Self::Struct(y)) => {
                for ((k, l), (j, r)) in x.fields().zip(y.fields()) {
                    if k != j {
                        return Ok(k.cmp(&j));
                    }
                    let ord = l.variant_compare(r)?;
                    if !ord.is_eq() {
                        return Ok(ord);
                    }
                }
                Ok(x.values.len().cmp(&y.values.len()))
            }
            _ => a.compare(b),
        }
    }
}

// Split only at the current list depth. Never evaluate the string as SQL.
fn parse_list(text: &str, ty: Type) -> Result<Value> {
    let invalid = || Error::Conversion("invalid list text");
    let body = text
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(invalid)?;
    let mut items = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut start = 0;
    let child = ty.child()?;
    for (i, c) in body.char_indices().chain([(body.len(), ',')]) {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '[' => depth += 1,
            ']' => depth = depth.checked_sub(1).ok_or_else(invalid)?,
            ',' if depth == 0 => {
                let token = body[start..i].trim();
                if start == 0 && i == body.len() && token.is_empty() {
                    break;
                }
                let value = if token.eq_ignore_ascii_case("null") {
                    Value::Null
                } else {
                    let text = if token.starts_with(['\'', '"']) {
                        let inner = token[1..].strip_suffix(&token[..1]).ok_or_else(invalid)?;
                        let mut chars = inner.chars();
                        let mut decoded = String::with_capacity(inner.len());
                        while let Some(c) = chars.next() {
                            decoded.push(if c == '\\' {
                                chars.next().ok_or_else(invalid)?
                            } else {
                                c
                            });
                        }
                        decoded
                    } else {
                        token.to_owned()
                    };
                    let value = Value::Text(text);
                    if child == Type::Variant {
                        value.cast(Type::Variant)?
                    } else {
                        value.cast_payload(child.clone())?
                    }
                };
                items.push(value);
                start = i + 1;
            }
            _ => (),
        }
    }
    if quote.is_some() || depth != 0 {
        return Err(invalid());
    }
    crate::List::build(ty, items)
}

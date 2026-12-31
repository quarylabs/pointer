use super::{Result, Type, Value};
use std::fmt::{self, Write};

/// Canonical binary digits. Length and leading zeroes participate in comparison.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "String")]
pub struct BitString(Box<str>);

// Snapshots must already be canonical; SQL input syntax is not a wire format.
impl TryFrom<String> for BitString {
    type Error = String;

    fn try_from(digits: String) -> Result<Self> {
        if digits.is_empty() {
            return Err("Cannot cast empty string to BIT".into());
        }
        if let Some(c) = digits.chars().find(|c| !matches!(c, '0' | '1')) {
            return Err(invalid_digit(c));
        }
        Ok(Self(digits.into_boxed_str()))
    }
}

fn invalid_digit(c: char) -> String {
    format!("Invalid character encountered in string -> bit conversion: '{c}'")
}

impl fmt::Display for BitString {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl BitString {
    pub(crate) fn bit_length(&self) -> i64 {
        self.0.len() as i64
    }

    pub(crate) fn octet_length(&self) -> i64 {
        self.0.len().div_ceil(8) as i64
    }

    pub(crate) fn padded(input: Value, length: Value) -> Result<Value> {
        if matches!(input, Value::Null) || matches!(length, Value::Null) {
            return Ok(Value::Null);
        }
        let Value::Int(n) = length else {
            return Err("bitstring expects an INTEGER length".into());
        };
        let n = usize::try_from(n)
            .map_err(|_| "Invalid Input Error: The bitstring length cannot be negative")?;
        let digits = match &input {
            Value::Text(s) => s.as_str(),
            Value::Bit(bits) => &*bits.0,
            _ => return Err("bitstring expects BIT or VARCHAR".into()),
        };
        if n < digits.len() {
            return Err(
                "Invalid Input Error: Length must be equal or larger than input string".into(),
            );
        }
        let bits = match input {
            Value::Bit(bits) => bits,
            Value::Text(s) => {
                Self::try_from(s).map_err(|err| format!("Conversion Error: {err}"))?
            }
            _ => unreachable!(),
        };
        if n == bits.0.len() {
            return Ok(Value::Bit(bits));
        }
        let mut result = String::new();
        result
            .try_reserve_exact(n)
            .map_err(|_| "BIT result too large")?;
        result.extend(std::iter::repeat_n('0', n - bits.0.len()));
        result.push_str(&bits.0);
        Ok(Value::Bit(Self(result.into_boxed_str())))
    }

    fn parse(s: String) -> Result<Self> {
        if s.is_empty() {
            return Ok(Self("0".into()));
        }
        let Some(hex) = s.strip_prefix('x') else {
            return s.try_into();
        };
        let mut digits = String::new();
        digits
            .try_reserve_exact(hex.len().saturating_mul(4))
            .map_err(|_| "BIT input too large")?;
        for c in hex.chars() {
            let n = c.to_digit(16).ok_or_else(|| invalid_digit(c))?;
            write!(digits, "{n:04b}").expect("writing to String");
        }
        digits.try_into()
    }

    pub(super) fn from_value(value: Value) -> Result<Self> {
        let digits = match value {
            Value::Text(s) => return Self::parse(s),
            Value::Bool(b) => format!("{:08b}", u8::from(b)),
            Value::TinyInt(n) => format!("{n:08b}"),
            Value::SmallInt(n) => format!("{n:016b}"),
            Value::Int(n) => format!("{n:032b}"),
            Value::BigInt(n) => format!("{n:064b}"),
            Value::HugeInt(n) => format!("{n:0128b}"),
            Value::Float(n) => format!("{:032b}", n.to_bits()),
            Value::Real(n) => format!("{:064b}", n.to_bits()),
            _ => return Err("unsupported cast to BIT".into()),
        };
        Ok(Self(digits.into_boxed_str()))
    }

    fn word(&self, width: usize, name: &str) -> Result<u128> {
        if self.0.len() > width {
            return Err(format!("Bitstring doesn't fit inside of {name}"));
        }
        u128::from_str_radix(&self.0, 2).map_err(|_| "invalid BIT value".into())
    }

    pub(super) fn cast(&self, ty: Type) -> Result<Value> {
        // Zero-extend first, then reinterpret the destination width's sign bit.
        Ok(match ty {
            Type::Bool => Value::Bool(self.word(8, "UINT8")? != 0),
            Type::TinyInt => Value::TinyInt(self.word(8, "INT8")? as i8),
            Type::SmallInt => Value::SmallInt(self.word(16, "INT16")? as i16),
            Type::Int => Value::Int(self.word(32, "INT32")? as i32),
            Type::BigInt => Value::BigInt(self.word(64, "INT64")? as i64),
            Type::HugeInt => Value::HugeInt(self.word(128, "INT128")? as i128),
            Type::Float => Value::Float(f32::from_bits(self.word(32, "FLOAT")? as u32)),
            Type::Double => Value::Real(f64::from_bits(self.word(64, "DOUBLE")? as u64)),
            _ => return Err("unsupported cast from BIT".into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_only_accept_canonical_digits() {
        for invalid in ["", "x1", "02", "1 ", "０"] {
            let encoded = rmp_serde::to_vec(&invalid).unwrap();
            assert!(rmp_serde::from_slice::<BitString>(&encoded).is_err());
        }
        // The final pre-BIT variants retain their names and numeric tags.
        assert_eq!(rmp_serde::to_vec(&Type::TextList).unwrap(), b"\xa8TextList");
        assert_eq!(
            rmp_serde::from_slice::<Type>(&[11]).unwrap(),
            Type::TextList
        );
        assert_eq!(
            rmp_serde::from_slice::<Value>(&[0x81, 10, 0x90]).unwrap(),
            Value::TextList(vec![])
        );
    }
}

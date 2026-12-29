use super::{Result, Type, Value};
use crate::{decimal::Decimal, list::Budget};
use num_bigint::BigInt;
use num_traits::{FromPrimitive, ToPrimitive};
use std::f64::consts::{FRAC_PI_2, PI};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Projection {
    Value,
    TypeOf,
    IsNull,
}

pub(crate) struct Quantiles {
    fractions: Vec<f64>,
    list: bool,
    projection: Projection,
    width: u32,
    scale: u32,
    groups: Vec<Digest>,
    budget: Budget,
}

impl Quantiles {
    pub(super) fn new(value: Value, projection: Projection) -> Result<Self> {
        let values = match &value {
            Value::List(l) => l.as_slice(),
            _ => std::slice::from_ref(&value),
        };
        let mut fractions = Vec::with_capacity(values.len());
        for v in values {
            // DuckDB binds the second argument as FLOAT, including list elements.
            let q = v.real()? as f32;
            if !(0.0..=1.0).contains(&q) {
                return Err("APPROX_QUANTILE fractions must be between 0 and 1".into());
            }
            fractions.push(f64::from(q));
        }
        Ok(Self {
            fractions,
            list: matches!(value, Value::List(_)),
            projection,
            width: 0,
            scale: 0,
            groups: vec![],
            budget: Budget::default(),
        })
    }

    fn output_type(&self) -> Type {
        let decimal = Type::Decimal(self.width, self.scale);
        if self.list { decimal.list() } else { decimal }
    }

    pub(super) fn bind(&mut self, input: Type) -> Result<Type> {
        let Type::Decimal(width, scale) = input else {
            return Err("APPROX_QUANTILE requires DECIMAL input".into());
        };
        self.width = width;
        self.scale = scale;
        Ok(if self.projection == Projection::TypeOf {
            Type::Text
        } else if self.projection == Projection::IsNull {
            Type::Bool
        } else {
            self.output_type()
        })
    }

    pub(super) fn add(&mut self, group: usize, value: Value) -> Result<()> {
        if self.projection == Projection::TypeOf {
            return Ok(());
        }
        // Fixed-size DECIMAL sketches store unscaled integers. Wider BIGNUM
        // decimals instead sketch the scaled value to avoid double overflow.
        let x = if self.width <= 38 {
            value
                .scaled(self.scale)?
                .to_f64()
                .ok_or("decimal out of range")?
        } else {
            value.real()?
        };
        if group >= self.groups.len() {
            self.groups
                .try_reserve(group + 1 - self.groups.len())
                .map_err(|_| "too many quantile groups")?;
            self.groups.resize_with(group + 1, Digest::default);
        }
        self.groups[group].add(x)
    }

    pub(super) fn finish(&mut self, group: usize) -> Result<Value> {
        if self.projection == Projection::TypeOf {
            return Ok(Value::Text(self.output_type().sql_name()?));
        }
        let ty = self.output_type();
        let digest = self.groups.get_mut(group).filter(|d| d.count > 0);
        if self.projection == Projection::IsNull {
            return Ok(Value::Bool(digest.is_none()));
        }
        let Some(digest) = digest else {
            return Ok(Value::Null);
        };
        let mut digest = std::mem::take(digest);
        digest.compress()?;
        let width = self.width;
        let scale = self.scale;
        let limit = BigInt::from(10u8).pow(width) - 1u8;
        let decode = |q: f64| -> Result<Value> {
            let x = digest.quantile(q);
            if !x.is_finite() {
                return Err("non-finite approximate quantile".into());
            }
            let coefficient = if width <= 38 {
                BigInt::from_f64(x.round_ties_even()).unwrap()
            } else {
                // BIGNUM decimals round exact binary halfway cases away from zero.
                let (mantissa, exponent, sign) = num_traits::Float::integer_decode(x);
                let mut n = BigInt::from(mantissa) * BigInt::from(10u8).pow(scale);
                if exponent < 0 {
                    n += BigInt::from(1) << (-exponent - 1);
                    n >>= -exponent;
                } else {
                    n <<= exponent;
                }
                n * sign
            };
            // Conversion to DOUBLE can round the largest coefficient up to 10^width.
            Ok(Value::Decimal(Box::new(Decimal {
                width,
                scale,
                coefficient: coefficient.clamp(-&limit, limit.clone()),
            })))
        };
        if !self.list {
            return decode(self.fractions[0]);
        }
        let mut values = Vec::new();
        for &q in &self.fractions {
            let v = decode(q)?;
            self.budget.charge(&v)?;
            values.push(v);
        }
        crate::List::build(ty, values)
    }
}

#[derive(Clone, Copy)]
struct Centroid {
    mean: f64,
    weight: f64,
}

#[derive(Default)]
struct Digest {
    count: usize,
    pending: Vec<Centroid>,
    sorted: Vec<Centroid>,
    min: f64,
    max: f64,
}

// Single-stream t-digest with DuckDB's compression and arcsine scale.
const COMPRESSION: usize = 100;

impl Digest {
    fn add(&mut self, mean: f64) -> Result<()> {
        self.pending.push(Centroid { mean, weight: 1.0 });
        self.count += 1;
        if self.pending.len() > 8 * COMPRESSION {
            self.compress()?;
        }
        Ok(())
    }

    fn compress(&mut self) -> Result<()> {
        let first = self.sorted.is_empty();
        self.pending.append(&mut self.sorted);
        self.pending.sort_by(|a, b| a.mean.total_cmp(&b.mean));
        let n = self.count as f64;
        let mut cumulative = 0.;
        let mut limit = 0.;
        for c in self.pending.drain(..) {
            if cumulative + c.weight > limit {
                // Advance one unit in arcsine space, then map back to a rank.
                let angle = (2. * cumulative / n - 1.).asin();
                limit = n * (1. + (angle + PI / COMPRESSION as f64).min(FRAC_PI_2).sin()) / 2.;
                self.sorted.push(c);
            } else {
                let last = self.sorted.last_mut().unwrap();
                last.weight += c.weight;
                last.mean += c.weight * (c.mean - last.mean) / last.weight;
            }
            if !self.sorted.last().unwrap().mean.is_finite() {
                return Err("approximate quantile overflow".into());
            }
            cumulative += c.weight;
        }
        let lo = self.sorted[0].mean;
        let hi = self.sorted.last().unwrap().mean;
        self.min = if first { lo } else { self.min.min(lo) };
        self.max = if first { hi } else { self.max.max(hi) };
        Ok(())
    }

    fn quantile(&self, q: f64) -> f64 {
        let rank = q * self.count as f64;
        let first = self.sorted[0];
        if self.sorted.len() == 1 {
            return first.mean;
        }
        if rank <= first.weight / 2. {
            return self.min + 2. * rank / first.weight * (first.mean - self.min);
        }
        let mut end = first.weight;
        let mut prev = first;
        for &next in &self.sorted[1..] {
            let right = end + next.weight / 2.;
            if rank <= right {
                let left = end - prev.weight / 2.;
                return ((prev.mean * (right - rank) + next.mean * (rank - left)) / (right - left))
                    .clamp(prev.mean, next.mean);
            }
            end += next.weight;
            prev = next;
        }
        self.max
    }
}

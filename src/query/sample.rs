use super::{Parser, Result, Token};
use crate::{Row, random::Pcg};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Clone)]
pub(crate) struct Sample {
    size: Size,
    seed: Option<u64>,
    connection: crate::random::Connection,
}

#[derive(Clone, Copy)]
enum Size {
    Rows(usize),
    Fraction(f64),
}

impl Parser {
    fn sample_seed(&mut self) -> Result<u64> {
        if let Some(Token::Number(n, false)) = self.tokens.next()
            && let Ok(seed) = n.parse::<u64>()
            && seed <= i64::MAX as u64
        {
            return Ok(seed);
        }
        Err("expected nonnegative signed 64-bit sample seed".into())
    }

    pub(super) fn sample(&mut self) -> Result<Option<Sample>> {
        if !self.keyword("using") {
            return Ok(None);
        }
        self.require("sample")?;
        let explicit = self.keyword("reservoir");
        let prefix = explicit || self.peek() == &Token::LParen;
        if prefix {
            self.expect(Token::LParen)?;
        }
        let Some(Token::Number(number, false)) = self.tokens.next() else {
            return Err("expected sample size".into());
        };
        let percentage = self.eat(Token::Mod) || self.keyword("percent");
        let size = if percentage {
            let percent = number.parse::<f64>().map_err(|_| "invalid percentage")?;
            if !(0.0..=100.0).contains(&percent) {
                return Err("sample percentage out of range".into());
            }
            Size::Fraction(percent / 100.0)
        } else {
            self.keyword("rows");
            let rows = number
                .parse::<i64>()
                .map_err(|_| "expected integer sample size")?;
            Size::Rows(usize::try_from(rows).map_err(|_| "invalid sample size")?)
        };
        let mut seed = None;
        if prefix {
            if percentage && !explicit {
                return Err("percentage samples require explicit RESERVOIR".into());
            }
            self.expect(Token::RParen)?;
            if self.keyword("repeatable") {
                self.expect(Token::LParen)?;
                seed = Some(self.sample_seed()?);
                self.expect(Token::RParen)?;
            }
        } else if self.eat(Token::LParen) {
            self.require("reservoir")?;
            if self.eat(Token::Comma) {
                seed = Some(self.sample_seed()?);
            }
            self.expect(Token::RParen)?;
        } else if percentage {
            return Err("percentage samples require explicit RESERVOIR".into());
        }
        Ok(Some(Sample {
            size,
            seed,
            connection: self.random.clone(),
        }))
    }
}

// DuckDB's ReservoirSamplePercentage uses independent 100k reservoirs.
// Only the last block can be sampled a second time, with a rounded target.
const BLOCK: usize = 100_000;
const VECTOR: usize = 2048;

fn last_count(n: usize, fraction: f64, capacity: usize, first: bool) -> usize {
    if first || n > capacity {
        capacity.min((n as f64 * fraction).round() as usize)
    } else {
        n
    }
}

impl Sample {
    pub(super) fn count(&self, n: usize) -> usize {
        match self.size {
            Size::Rows(k) => k.min(n),
            Size::Fraction(f) => {
                let cap = (BLOCK as f64 * f) as usize;
                let full = n.saturating_sub(1) / BLOCK;
                full * cap + last_count(n - full * BLOCK, f, cap, full == 0)
            }
        }
    }

    pub(super) fn engine(&self) -> Pcg {
        Pcg::new(self.seed.unwrap_or_else(|| self.connection.sample_seed()))
    }

    pub(super) fn indices(&self, n: usize, mut rng: Pcg) -> Vec<usize> {
        let mut indices = Vec::with_capacity(self.count(n));
        match self.size {
            Size::Rows(k) => reservoir(&mut indices, 0..n, 0, k, &mut rng),
            Size::Fraction(f) => {
                let cap = (BLOCK as f64 * f) as usize;
                for start in (0..n).step_by(BLOCK) {
                    let end = (start + BLOCK).min(n);
                    let offset = indices.len();
                    reservoir(
                        &mut indices,
                        start..end,
                        start % VECTOR,
                        cap,
                        &mut Pcg::new(rng.next().into()),
                    );
                    if end == n && (start == 0 || end - start > cap) {
                        let last = indices.split_off(offset);
                        let k = last_count(end - start, f, cap, start == 0);
                        reservoir(
                            &mut indices,
                            last.into_iter(),
                            0,
                            k,
                            &mut Pcg::new(rng.next().into()),
                        );
                    }
                }
            }
        }
        debug_assert_eq!(indices.len(), self.count(n));
        indices
    }

    pub(super) fn apply(self, mut rows: Cow<'_, [Row]>, rng: Pcg) -> Cow<'_, [Row]> {
        Cow::Owned(
            self.indices(rows.len(), rng)
                .into_iter()
                .map(|i| match &mut rows {
                    Cow::Borrowed(data) => data[i].clone(),
                    Cow::Owned(data) => std::mem::take(&mut data[i]),
                })
                .collect(),
        )
    }
}

fn pick(i: usize, len: usize, rng: &mut Pcg) -> usize {
    i + ((u64::from(rng.next()) * (len - i) as u64) >> 32) as usize
}

fn shuffle(values: &mut [usize], count: usize, rng: &mut Pcg) {
    for i in 0..count {
        let j = pick(i, values.len(), rng);
        values.swap(i, j);
    }
}

// DuckDB's vector reservoir: shuffle the initial fill, then replace a
// stochastic fraction of distinct slots with distinct incoming rows.
fn reservoir(
    output: &mut Vec<usize>,
    mut input: impl ExactSizeIterator<Item = usize>,
    offset: usize,
    k: usize,
    rng: &mut Pcg,
) {
    if k == 0 {
        return;
    }
    let start = output.len();
    let mut seen = 0;
    let mut slots = Vec::new();
    let mut swaps = Vec::new();
    while input.len() > 0 {
        let len = input.len().min(VECTOR - (offset + seen) % VECTOR);
        let fill = k.saturating_sub(seen).min(len);
        if fill > 0 {
            output.extend(input.by_ref().take(fill));
            shuffle(&mut output[start + seen..], fill, rng);
        }
        seen += len;
        let remaining = len - fill;
        if remaining == 0 {
            continue;
        }
        let expected = remaining as f64 / seen as f64 * k as f64;
        let draw = rng.word() as f64 / (1_u128 << 64) as f64;
        let replace = expected as usize + usize::from(draw < expected.fract());
        let mut incoming: Vec<_> = input.by_ref().take(remaining).collect();
        if replace == 0 {
            continue;
        }
        shuffle(&mut incoming, replace, rng);
        // Undo the partial shuffle instead of rebuilding all k slots per vector.
        if slots.is_empty() {
            slots.extend(0..k);
        }
        for (i, row) in incoming.into_iter().take(replace).enumerate() {
            let j = pick(i, k, rng);
            slots.swap(i, j);
            swaps.push(j);
            output[start + slots[i]] = row;
        }
        for (i, j) in swaps.drain(..).enumerate().rev() {
            slots.swap(i, j);
        }
        // DuckDB transitions only after a vector actually replaces a slot.
        if seen >= 60 * VECTOR {
            weighted(&mut output[start..], input, seen, rng);
            return;
        }
    }
    // GetChunk drains from the back, preserving order inside each vector.
    let sample = &mut output[start..];
    sample.reverse();
    for chunk in sample.chunks_mut(VECTOR) {
        chunk.reverse();
    }
}

// Uniform integer in [0, bound) with multiply-high and rejection.
fn bounded(rng: &mut Pcg, bound: u32) -> usize {
    let threshold = bound.wrapping_neg() % bound;
    loop {
        let product = u64::from(rng.next()) * u64::from(bound);
        if product as u32 >= threshold {
            return (product >> 32) as usize;
        }
    }
}

// The pinned Linux build's std::shuffle packs two successive choices
// into one draw when their product fits in the generator's range.
fn shuffle_weights(weights: &mut [f64], rng: &mut Pcg) {
    let mut i = 1;
    if weights.len() <= u16::MAX as usize {
        if weights.len().is_multiple_of(2) {
            weights.swap(1, bounded(rng, 2));
            i += 1;
        }
        while i < weights.len() {
            let pair = bounded(rng, ((i + 1) * (i + 2)) as u32);
            weights.swap(i, pair / (i + 2));
            weights.swap(i + 1, pair % (i + 2));
            i += 2;
        }
    } else {
        for i in 1..weights.len() {
            weights.swap(i, bounded(rng, (i + 1) as u32));
        }
    }
}

fn weighted(
    sample: &mut [usize],
    mut input: impl ExactSizeIterator<Item = usize>,
    seen: usize,
    rng: &mut Pcg,
) {
    // Reconstruct the top k uniform order statistics for the rows already seen.
    let mut bound = 1.0;
    let mut weights: Vec<_> = (0..sample.len())
        .map(|i| {
            let draw = rng.word() as f64 / (1_u128 << 64) as f64;
            bound *= draw.powf(1.0 / (seen - i) as f64);
            bound.max(f64::MIN_POSITIVE)
        })
        .collect();
    shuffle_weights(&mut weights, rng);
    // Positive floats sort by bits. At equal weights pop the larger slot first.
    let mut heap: BinaryHeap<_> = weights
        .into_iter()
        .enumerate()
        .map(|(i, w)| (Reverse(w.to_bits()), i))
        .collect();
    while let Some(mut top) = heap.peek_mut() {
        let (Reverse(bits), slot) = *top;
        let threshold = f64::from_bits(bits);
        let draw = f64::from(rng.next()) / 4294967296.0;
        let distance = draw.ln() / threshold.ln();
        let skip = if distance.is_finite() {
            (distance.ceil() as usize).saturating_sub(1)
        } else {
            1
        };
        if skip >= input.len() {
            break;
        }
        sample[slot] = input.nth(skip).unwrap();
        let weight = threshold + f64::from(rng.next()) / 4294967296.0 * (1.0 - threshold);
        *top = (Reverse(weight.to_bits()), slot);
    }
    let slots = sample.to_vec();
    for row in sample {
        *row = slots[heap.pop().unwrap().1];
    }
}

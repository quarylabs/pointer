use super::{Parser, Result, Token};
use crate::{Row, random::Pcg};
use std::borrow::Cow;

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
                seed = Some(self.nonnegative_integer()? as u64);
                self.expect(Token::RParen)?;
            }
        } else if self.eat(Token::LParen) {
            self.require("reservoir")?;
            if self.eat(Token::Comma) {
                seed = Some(self.nonnegative_integer()? as u64);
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
    }
    // GetChunk drains from the back, preserving order inside each vector.
    let sample = &mut output[start..];
    sample.reverse();
    for chunk in sample.chunks_mut(VECTOR) {
        chunk.reverse();
    }
}

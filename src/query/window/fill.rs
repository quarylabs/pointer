use super::{Result, Row, Type, Value};

// Keep only original observations as anchors. The bounding pair advances
// monotonically, clamping to the first/last pair for extrapolation.
pub(super) fn apply(
    indices: &[usize],
    keys: &[Value],
    output: &mut [Row],
    slot: usize,
) -> Result<()> {
    let valid = |v: &Value| v.real().is_ok_and(f64::is_finite);
    let anchors: Vec<_> = indices
        .iter()
        .enumerate()
        .filter(|&(_, &i)| valid(&keys[i]) && valid(&output[i][slot]))
        .map(|(pos, _)| pos)
        .collect();
    if anchors.is_empty() {
        return Ok(());
    }
    let mut left = 0;
    for (pos, &i) in indices.iter().enumerate() {
        if output[i][slot] != Value::Null || !valid(&keys[i]) {
            continue;
        }
        while left + 2 < anchors.len() && anchors[left + 1] < pos {
            left += 1;
        }
        let a = indices[anchors[left]];
        output[i][slot] = if anchors.len() == 1 {
            output[a][slot].clone()
        } else {
            let b = indices[anchors[left + 1]];
            interpolate(
                &keys[i],
                &keys[a],
                &keys[b],
                &output[a][slot],
                &output[b][slot],
            )?
        };
    }
    Ok(())
}

fn interpolate(x: &Value, a: &Value, b: &Value, lo: &Value, hi: &Value) -> Result<Value> {
    let ty = lo.ty();
    let (k, start, end) = (x.real()?, a.real()?, b.real()?);
    let ratio = if start == end {
        0.0
    } else if (end - start).is_finite() {
        (k - start) / (end - start)
    } else {
        let scale = start.abs().max(end.abs());
        (k / scale - start / scale) / (end / scale - start / scale)
    };
    let (y0, y1) = (lo.real()?, hi.real()?);
    let result = (y1 - y0).mul_add(ratio, y0);
    if !ty.integer() {
        let value = if ty == Type::Double && !(y1 - y0).is_finite() {
            y0 * (1.0 - ratio) + y1 * ratio
        } else {
            result
        };
        return Ok(Value::Real(value).cast(ty).unwrap_or(Value::Null));
    }

    let (l, h) = (lo.integer().unwrap(), hi.integer().unwrap());
    if ty == Type::HugeInt {
        if !(0.0..=1.0).contains(&ratio) {
            return Ok(Value::Real(result.trunc()).cast(ty).unwrap_or(Value::Null));
        }
        let offset = (l.abs_diff(h) as f64 * ratio) as u128;
        return Ok(Value::HugeInt(if l <= h {
            l.saturating_add_unsigned(offset).min(h)
        } else {
            l.saturating_sub_unsigned(offset).max(h)
        }));
    }

    if a.ty() != Type::HugeInt
        && let (Some(k), Some(start), Some(end)) = (as_i64(x), as_i64(a), as_i64(b))
        && start != end
        && !(start.min(end)..=start.max(end)).contains(&k)
    {
        let negative = (k < start) != (end < start);
        return Ok(extrapolate(
            l,
            h,
            negative,
            k.abs_diff(start).into(),
            start.abs_diff(end).into(),
        )
        .and_then(|n| Value::HugeInt(n).cast(ty).ok())
        .unwrap_or(Value::Null));
    }
    if !(0.0..=1.0).contains(&ratio) {
        if !ratio.is_finite() {
            return Ok(Value::Null);
        }
        if l == h || ratio.abs() <= 2f64.powi(-65) {
            return Ok(lo.clone());
        }
        if ratio.abs() >= 2f64.powi(64) {
            return Ok(Value::Null);
        }
        // A floating key gives a binary fraction. Preserve it until after scaling.
        let bits = ratio.abs().to_bits();
        let mantissa = u128::from((bits & ((1 << 52) - 1)) | (1 << 52));
        let shift = 1023 + 52 - (bits >> 52) as i32;
        return Ok(extrapolate(
            l,
            h,
            ratio < 0.0,
            mantissa << (-shift).max(0),
            1 << shift.max(0),
        )
        .and_then(|n| Value::HugeInt(n).cast(ty).ok())
        .unwrap_or(Value::Null));
    }
    let value = if result <= y0.min(y1) {
        l.min(h)
    } else if result >= y0.max(y1) {
        l.max(h)
    } else {
        result as i128
    };
    Value::HugeInt(value).cast(ty)
}

fn as_i64(v: &Value) -> Option<i64> {
    v.integer().and_then(|i| i.try_into().ok())
}

// For signed values up to 64 bits the product fits u128. Round the offset
// from the smaller anchor once, ties to even, even for decreasing pairs.
fn extrapolate(l: i128, h: i128, mut negative: bool, n: u128, d: u128) -> Option<i128> {
    let span = l.abs_diff(h);
    let product = span * n;
    let (mut offset, rem) = (product / d, product % d);
    if l > h {
        offset = if negative {
            span + offset
        } else {
            offset - span
        };
        negative = !negative;
    }
    if rem > d - rem || (rem == d - rem && offset % 2 == 1) {
        offset += 1;
    }
    let offset = i128::from(u64::try_from(offset).ok()?);
    Some(l.min(h) + if negative { -offset } else { offset })
}

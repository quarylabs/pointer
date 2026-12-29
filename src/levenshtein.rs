use super::{Result, Value};

pub(super) fn eval(left: Value, right: Value) -> Result<Value> {
    match (left, right) {
        (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
        (Value::Text(a), Value::Text(b)) => {
            let edits = distance(&a, &b);
            Ok(Value::BigInt(
                edits
                    .try_into()
                    .map_err(|_| "levenshtein distance overflow")?,
            ))
        }
        _ => Err("levenshtein expects two VARCHAR arguments".into()),
    }
}

fn distance(a: &str, b: &str) -> usize {
    if a == b {
        return 0;
    }
    let (m, n) = (a.chars().count(), b.chars().count());
    if m == 0 || n == 0 {
        return m.max(n);
    }
    let (long, short) = if m >= n { (a, b) } else { (b, a) };
    let width = m.min(n);
    let mut row: Vec<_> = (0..=width).collect();
    for (i, x) in long.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in short.chars().enumerate() {
            // row[j] is current; row[j + 1] still belongs to the previous row.
            let above = row[j + 1];
            row[j + 1] = (row[j].min(above) + 1).min(diagonal + usize::from(x != y));
            diagonal = above;
        }
    }
    row[width]
}

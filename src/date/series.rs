use super::{Expr, Result, Type, Value};
use std::cmp::Ordering;

pub(crate) fn bind(args: &mut [Expr], types: &[Type]) -> Result<()> {
    if args.len() != 3 {
        return Err("expected timestamp bounds and an interval".into());
    }
    if !types[..2].iter().any(|t| t.temporal())
        && (types[2] != Type::Interval || types[..2] == [Type::Text, Type::Text])
    {
        return Err("expected a temporal range".into());
    }
    for ((arg, ty), target) in args.iter_mut().zip(types.iter().copied()).zip([
        Type::Timestamp,
        Type::Timestamp,
        Type::Interval,
    ]) {
        if ty != target
            && ty != Type::Null
            && !(target == Type::Timestamp && ty == Type::Date)
            && !matches!(arg, Expr::Literal(Value::Text(_)))
        {
            return Err("invalid timestamp range argument".into());
        }
        arg.coerce(target);
    }
    Ok(())
}

pub(crate) fn generate(
    args: &[Value],
    inclusive: bool,
    allow_zero: bool,
    mut emit: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    use Value::{Interval, Timestamp};
    if args.contains(&Value::Null) {
        return Ok(());
    }
    let [Timestamp(start), Timestamp(stop), Interval(step)] = args else {
        return Err("invalid timestamp range arguments".into());
    };
    let direction = step.series_direction()?;
    if direction == Ordering::Equal {
        return if allow_zero {
            Ok(())
        } else {
            Err("zero range step".into())
        };
    }
    if !start.date().finite() || !stop.date().finite() {
        return Err("infinite interval bounds".into());
    }
    let mut current = *start;
    while stop.cmp(&current) == direction || (inclusive && current == *stop) {
        emit(Timestamp(current))?;
        // Month-end clamping applies to each previous result, not start + n * step.
        current = step.shift(current)?;
    }
    Ok(())
}

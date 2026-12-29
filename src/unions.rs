use super::{Expr, Result, Type, Value, structs::Schema};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Union {
    pub(crate) schema: Arc<Schema>,
    pub(crate) index: usize,
    pub(crate) payload: Value,
}

impl Union {
    pub fn member(&self) -> (&str, &Value) {
        (
            self.schema.fields[self.index]
                .0
                .as_deref()
                .expect("named UNION member"),
            &self.payload,
        )
    }

    pub(crate) fn convert(
        value: Value,
        source: &Type,
        schema: Arc<Schema>,
        trying: bool,
    ) -> Result<Value> {
        if *source == Type::Null || matches!(source, Type::Union(s) if *s == schema) {
            return Ok(value);
        }
        // A constructor selects by name, even for NULL or duplicate payload types.
        if let Type::Union(input) = source
            && let [(Some(name), ty)] = input.fields.as_slice()
            && let Some(index) = schema.find(name)
        {
            let Value::Union(u) = value else {
                return Ok(Value::Null);
            };
            let target = &schema.fields[index].1;
            // Only containers can recover individual child failures. A failed
            // scalar cast must null the UNION, not create a tagged NULL.
            let try_children = trying && matches!(target, Type::List(_) | Type::Struct(_));
            let payload = Arc::unwrap_or_clone(u)
                .payload
                .cast_child(ty, target, try_children)?;
            return Ok(Value::Union(Arc::new(Self {
                schema,
                index,
                payload,
            })));
        }
        let mut best = None;
        let mut ambiguous = false;
        for (index, (_, ty)) in schema.fields.iter().enumerate() {
            if let Some(cost) = implicit_cost(source, ty) {
                match best {
                    Some((min, _)) if cost > min => (),
                    Some((min, _)) if cost == min => ambiguous = true,
                    _ => {
                        best = Some((cost, index));
                        ambiguous = false;
                    }
                }
            }
        }
        if ambiguous {
            return Err("ambiguous UNION member".into());
        }
        let (_, index) = best.ok_or("no matching UNION member")?;
        let payload = match &schema.fields[index].1 {
            Type::Union(inner) => Self::convert(value, source, inner.clone(), trying)?,
            ty => value.cast_to(ty)?,
        };
        Ok(Value::Union(Arc::new(Self {
            schema,
            index,
            payload,
        })))
    }
}

// Relative target costs from DuckDB's cast_rules.cpp. Only implicit
// conversions participate, even for an explicit cast to the UNION.
fn implicit_cost(source: &Type, target: &Type) -> Option<u8> {
    use Type::*;
    if source == target {
        return Some(0);
    }
    if let Union(schema) = target {
        return schema
            .fields
            .iter()
            .filter_map(|(_, ty)| implicit_cost(source, ty))
            .min();
    }
    let allowed = match source {
        t if t.integer() => {
            (target.integer() && t.clone().common(target.clone()) == *target)
                || matches!(target, Float | Double | Decimal(..) | BigNum)
        }
        Float => *target == Double,
        Decimal(..) => matches!(target, Float | Double | Decimal(..)),
        Date => *target == Timestamp,
        _ => false,
    };
    allowed.then_some(match target {
        BigInt => 101,
        Int => 102,
        HugeInt => 103,
        Double => 104,
        Decimal(..) => 105,
        BigNum => 106,
        Timestamp => 120,
        _ => 110,
    })
}

impl Expr {
    // Keep the bound input type: evaluating NULL::INT and NULL produces
    // the same Value, but only the former selects a member.
    pub(crate) fn assign_union(&mut self, target: &Type) {
        if matches!(target, Type::Union(_)) {
            let input = std::mem::replace(self, Self::Literal(Value::Null));
            *self = Self::Cast(Box::new(input), target.clone(), false);
        }
    }
}

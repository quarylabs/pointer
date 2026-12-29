use super::{Expr, GroupKey, HashSet, Result, Type, Value};
use crate::Row;
use crate::structs::{Schema, Struct};
use std::sync::Arc;

// Fold once per projection over the input snapshot, after scan pushdown, before remaining filters and LIMIT.
pub(crate) fn summarize(arg: &Expr, columns: &[Type], rows: &[Row]) -> Result<Expr> {
    if !supported(arg) {
        return Err("unsupported STATS expression".into());
    }
    let ty = arg.ty(columns);
    let mut stats = Stats::new(&ty)?;
    let mut keys = HashSet::new();
    for row in rows {
        if let Expr::Slot(i) = arg {
            let value = &row[*i];
            if !matches!(value, Value::Null) {
                keys.insert(GroupKey::typed(value, ty.clone()));
            }
            stats.add(value)?;
        } else {
            match arg.eval(row) {
                Ok(value) => stats.add(&value)?,
                Err(error) => {
                    // Bind the schema but defer the fault for CASE, COALESCE and TYPEOF.
                    let schema = Stats::new(&ty)?.finish(&ty, None)?.ty();
                    return Ok(Expr::StructCall(
                        crate::StructFn::FailedStats(Box::new(error)),
                        vec![],
                        schema,
                    ));
                }
            }
        }
    }
    // Empty and schema-only scans must still bind fields on direct columns.
    let distinct = (matches!(arg, Expr::Slot(_)) && (rows.is_empty() || !keys.is_empty()))
        .then_some(keys.len());
    Ok(Expr::Literal(stats.finish(&ty, distinct)?))
}

// Only evaluate deterministic expressions while binding the projection.
fn supported(arg: &Expr) -> bool {
    match arg {
        Expr::Slot(_) | Expr::Literal(_) => true,
        Expr::StructCall(_, args, _) => args.iter().all(supported),
        Expr::Cast(x, ..) | Expr::Neg(x) => supported(x),
        Expr::Binary(l, _, r) => supported(l) && supported(r),
        _ => false,
    }
}

#[derive(Default)]
struct Stats {
    null: bool,
    valid: bool,
    min: Option<Value>,
    max: Option<Value>,
    children: Vec<Stats>,
    unicode: bool,
    shortest: Option<usize>,
    longest: usize,
    total: usize,
}

impl Stats {
    fn new(ty: &Type) -> Result<Self> {
        let mut stats = Self::default();
        match ty {
            Type::Struct(schema) => {
                for (_, child) in &schema.fields {
                    stats.children.push(Self::new(child)?);
                }
            }
            Type::Mixed | Type::List(_) => return Err("unsupported STATS type".into()),
            _ => {}
        }
        Ok(stats)
    }

    fn add(&mut self, value: &Value) -> Result<()> {
        if matches!(value, Value::Null) {
            self.null = true;
            for child in &mut self.children {
                child.add(value)?;
            }
            return Ok(());
        }
        self.valid = true;
        if let Value::Struct(s) = value {
            for (child, v) in self.children.iter_mut().zip(&s.values) {
                child.add(v)?;
            }
            return Ok(());
        }
        if let Value::Text(s) = value {
            self.unicode |= !s.is_ascii();
            self.shortest = Some(self.shortest.unwrap_or(usize::MAX).min(s.len()));
            self.longest = self.longest.max(s.len());
            self.total += s.len();
        }
        if let Some(min) = &self.min
            && let Some(max) = &self.max
        {
            if value.compare(min)?.is_lt() {
                self.min = Some(value.clone());
            } else if value.compare(max)?.is_gt() {
                self.max = Some(value.clone());
            }
        } else {
            self.min = Some(value.clone());
            self.max = Some(value.clone());
        }
        Ok(())
    }

    fn finish(self, ty: &Type, distinct: Option<usize>) -> Result<Value> {
        let mut fields = vec![];
        if let Type::Struct(schema) = ty {
            let mut children = vec![];
            for ((name, child_ty), child) in schema.fields.iter().zip(self.children) {
                children.push((name.clone(), child.finish(child_ty, None)?));
            }
            fields.push((
                Some("child_stats".into()),
                pack(schema.named, children, ty)?,
            ));
        } else {
            fields.push((Some("min".into()), bound(self.min)));
            fields.push((Some("max".into()), bound(self.max)));
        }
        if *ty == Type::Text {
            fields.push((Some("has_unicode".into()), Value::Bool(self.unicode)));
            fields.push((
                Some("min_string_length".into()),
                self.shortest
                    .map_or(Value::Null, |n| Value::UBigInt(n as u64)),
            ));
            for (key, n) in [
                ("max_string_length", self.longest),
                ("total_string_length", self.total),
            ] {
                fields.push((Some(key.into()), Value::UBigInt(n as u64)));
            }
        }
        fields.push((Some("has_null".into()), Value::Bool(self.null)));
        fields.push((Some("has_no_null".into()), Value::Bool(self.valid)));
        if let Some(distinct) = distinct {
            fields.push((
                Some("approx_unique".into()),
                Value::UBigInt(distinct as u64),
            ));
        }
        pack(true, fields, ty)
    }
}

fn pack(named: bool, fields: Vec<(Option<String>, Value)>, null_type: &Type) -> Result<Value> {
    let (types, values) = fields
        .into_iter()
        .map(|(name, v)| {
            let ty = match (&v, name.as_deref()) {
                (Value::Null, Some("min_string_length")) => Type::UBigInt,
                (Value::Null, _) => null_type.clone(),
                _ => v.ty(),
            };
            ((name, ty), v)
        })
        .unzip();
    let Type::Struct(schema) = Schema::checked(named, types)? else {
        return Err("invalid statistics schema".into());
    };
    Ok(Value::Struct(Arc::new(Struct { schema, values })))
}

fn bound(value: Option<Value>) -> Value {
    match value {
        Some(Value::Text(s)) => {
            use std::fmt::Write;
            let mut out = String::new();
            for b in s.bytes().take(12) {
                if (32..=126).contains(&b) && !matches!(b, b'\\' | b'\'' | b'"') {
                    out.push(char::from(b));
                } else {
                    write!(out, "\\x{b:02X}").unwrap();
                }
            }
            Value::Text(out)
        }
        other => other.unwrap_or(Value::Null),
    }
}

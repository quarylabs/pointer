use super::{Arc, Result, Schema, Struct, Type, Value};
use crate::List;
use crate::list::Budget;

pub(crate) enum Remap {
    Cast(Type),
    Default(Value),
    Struct(Arc<Schema>, Vec<(Option<usize>, Remap)>),
    List(Type, Box<Remap>),
}

fn fields(ty: &Type) -> Result<Vec<(&str, &Type)>> {
    match ty {
        Type::Struct(s) if s.named => Ok(s
            .fields
            .iter()
            .map(|(n, t)| (n.as_deref().unwrap(), t))
            .collect()),
        Type::List(child) => Ok(vec![("list", child)]),
        _ => Err("remap_struct expects a named STRUCT or LIST".into()),
    }
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let Value::Struct(s) = value else { return None };
    s.schema.find(key).map(|i| &s.values[i])
}

fn mapping_parts(value: &Value) -> Result<(&str, Option<&Value>)> {
    match value {
        Value::Text(name) => Ok((name, None)),
        Value::Struct(pair) if !pair.schema.named => match pair.values.as_slice() {
            [Value::Text(name), nested @ Value::Struct(_)] => Ok((name, Some(nested))),
            _ => Err("expected (source name, child mapping)".into()),
        },
        _ => Err("expected a source name or nested mapping".into()),
    }
}

impl Remap {
    pub(super) fn bind(
        source: &Type,
        target: &Type,
        mapping: &Value,
        defaults_ty: &Type,
        defaults: &Value,
    ) -> Result<Self> {
        if std::mem::discriminant(source) != std::mem::discriminant(target) {
            return Err("cannot change nested type in remap_struct".into());
        }
        let sources = fields(source)?;
        let targets = fields(target)?;
        let mut used = vec![None; sources.len()];
        for ty in [&mapping.ty(), defaults_ty] {
            match ty {
                Type::Null => (),
                Type::Struct(s) if s.named => {
                    for (key, _) in fields(ty)? {
                        if !targets
                            .iter()
                            .any(|(name, _)| name.eq_ignore_ascii_case(key))
                        {
                            return Err(format!("unknown remap target {key}").into());
                        }
                    }
                }
                _ => return Err("expected named STRUCT mapping and defaults".into()),
            }
        }
        let mut children = Vec::with_capacity(targets.len());
        for (key, ty) in targets {
            let default_ty = match defaults_ty {
                Type::Struct(s) => s.find(key).map(|i| &s.fields[i].1),
                _ => None,
            };
            let default = field(defaults, key).unwrap_or(&Value::Null);
            let Some(entry) = field(mapping, key) else {
                let Some(dt) = default_ty else {
                    return Err(format!("missing remap target {key}").into());
                };
                let value = if matches!(dt, Type::Struct(_)) && matches!(ty, Type::Struct(_)) {
                    // A default-only struct is independent of the source, even for NULL list elements.
                    Self::bind(ty, ty, &Value::Null, dt, default)?.apply(default.clone())?
                } else if dt == ty {
                    default.clone()
                } else {
                    return Err(format!("default for {key} must match the target type").into());
                };
                children.push((None, Self::Default(value)));
                continue;
            };
            let (name, nested) = mapping_parts(entry)?;
            let Some(index) = sources
                .iter()
                .position(|(n, _)| matches!(source, Type::List(_)) || n.eq_ignore_ascii_case(name))
            else {
                return Err(format!("unknown remap source {name}").into());
            };
            if used[index].replace(ty).is_some_and(|prev| prev != ty) {
                return Err("cannot map one source to different types".into());
            }
            let from = sources[index].1;
            let plan = if let Some(mapping) = nested {
                if default_ty.is_some_and(|dt| !matches!(dt, Type::Struct(_))) {
                    return Err(format!("expected STRUCT child defaults for {key}").into());
                }
                Self::bind(
                    from,
                    ty,
                    mapping,
                    default_ty.unwrap_or(&Type::Null),
                    default,
                )?
            } else {
                if default_ty.is_some() {
                    return Err(format!("duplicate remap target {key}").into());
                }
                if *from != Type::Null
                    && (from.depth() > 0 || ty.depth() > 0)
                    && std::mem::discriminant(from) != std::mem::discriminant(ty)
                {
                    return Err("cannot change nested type in remap_struct".into());
                }
                Self::Cast(ty.clone())
            };
            children.push((Some(index), plan));
        }
        match target {
            Type::Struct(s) => Ok(Self::Struct(s.clone(), children)),
            Type::List(_) => Ok(Self::List(target.clone(), Box::new(children.remove(0).1))),
            _ => unreachable!(),
        }
    }

    pub(super) fn apply(&self, input: Value) -> Result<Value> {
        self.apply_with_budget(input, &mut Budget::default())
    }

    fn apply_with_budget(&self, input: Value, budget: &mut Budget) -> Result<Value> {
        // Charge leaves before copying repeated defaults, and containers once per node.
        match (self, &input) {
            (Self::Default(value), _) => {
                budget.charge(value)?;
                return Ok(value.clone());
            }
            (Self::Cast(ty), _) => {
                let value = input.cast_to(ty)?;
                budget.charge(&value)?;
                return Ok(value);
            }
            _ => budget.charge(&Value::Null)?,
        }
        match (self, input) {
            (_, Value::Null) => Ok(Value::Null),
            (Self::List(ty, child), Value::List(list)) => {
                List::convert(ty.clone(), Arc::unwrap_or_clone(list).values, |v| {
                    child.apply_with_budget(v, budget)
                })
            }
            (Self::Struct(schema, children), Value::Struct(s)) => {
                let values = children
                    .iter()
                    .map(|(index, plan)| {
                        plan.apply_with_budget(
                            index.map_or(Value::Null, |i| s.values[i].clone()),
                            budget,
                        )
                    })
                    .collect::<Result<_>>()?;
                Ok(Value::Struct(Arc::new(Struct {
                    schema: schema.clone(),
                    values,
                })))
            }
            _ => Err("unexpected remap source type".into()),
        }
    }
}

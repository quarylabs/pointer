use super::{Expr, Input, MAX_PRODUCT_ROWS, Result, Type, Value};
use crate::{Row, list::Budget};
use std::borrow::Cow;

pub(super) fn element_type(ty: Type) -> Result<Type> {
    match ty {
        Type::Null => Ok(Type::Null),
        _ => ty.child(),
    }
}

impl Input<'_> {
    pub(super) fn unnest(
        &mut self,
        mut arg: Expr,
        alias: Option<String>,
        mut columns: Vec<String>,
    ) -> Result<()> {
        if columns.len() > 1 {
            return Err("too many column aliases".into());
        }
        arg.bind(&self.names, &self.columns)?;
        let ty = element_type(arg.ty(&self.columns))?;
        let width = self.columns.len();
        let mut exprs: Vec<_> = (0..width).map(Expr::Slot).collect();
        exprs.push(arg);
        self.rows = Cow::Owned(expand(&self.rows, None, &exprs, &[width])?);
        self.names.push(crate::Binding::new(
            Some(alias.unwrap_or_else(|| "unnest".into())),
            columns.pop().unwrap_or_else(|| "unnest".into()),
            width,
        ));
        self.columns.push(ty);
        Ok(())
    }
}

pub(super) fn expand(
    rows: &[Row],
    filter: Option<&Expr>,
    exprs: &[Expr],
    unnests: &[usize],
) -> Result<Vec<Row>> {
    let mut output = Vec::new();
    let mut budget = Budget::default();
    for row in rows {
        if let Some(predicate) = filter
            && !predicate.matches_filter(row, true)?
        {
            continue;
        }
        // Zip within one projection. Separate FROM sources expand successively.
        let mut lists = Vec::with_capacity(unnests.len());
        let mut temporary = Budget::default();
        let mut count = 0;
        for &i in unnests {
            let value = exprs[i].eval(row)?;
            if !matches!(exprs[i], Expr::Slot(_)) {
                temporary.charge(&value)?;
            }
            let list = match value {
                Value::List(list) => {
                    count = count.max(list.as_slice().len());
                    Some(list)
                }
                Value::Null => None,
                _ => return Err("expected list".into()),
            };
            lists.push(list);
        }
        if count == 0 {
            continue;
        }
        if count > MAX_PRODUCT_ROWS - output.len() {
            return Err("UNNEST row limit".into());
        }
        output
            .try_reserve(count)
            .map_err(|_| "not enough memory for UNNEST")?;
        let mut scalars = vec![Value::Null; exprs.len()];
        for (i, expr) in exprs.iter().enumerate() {
            if unnests.binary_search(&i).is_err() {
                scalars[i] = expr.eval(row)?;
                if !matches!(expr, Expr::Slot(_)) && matches!(scalars[i], Value::List(_)) {
                    budget.charge(&scalars[i])?;
                }
            }
        }
        for offset in 0..count {
            let mut values = Vec::with_capacity(exprs.len());
            let mut next = unnests.iter().zip(&lists).peekable();
            for (i, scalar) in scalars.iter().enumerate() {
                let value = if let Some((_, list)) = next.next_if(|&(&slot, _)| slot == i) {
                    list.as_ref()
                        .and_then(|l| l.as_slice().get(offset))
                        .unwrap_or(&Value::Null)
                } else {
                    scalar
                };
                // Repeated scalar lists share their immutable payload.
                if matches!(scalar, Value::List(_)) {
                    budget.charge_shared_slot()?;
                } else {
                    budget.charge(value)?;
                }
                values.push(value.clone());
            }
            output.push(values);
        }
    }
    Ok(output)
}

use super::*;
use crate::Binding;
use std::cell::Cell;
use std::collections::BTreeMap;

pub(crate) struct Pivot {
    source: Source,
    axes: Vec<Axis>,
    measure: Option<Aggregate>,
    label: Option<String>,
    groups: Vec<String>,
}

const COLUMN_LIMIT: usize = 100_000;

struct Axis {
    // A parenthesized tuple is one axis, unlike comma-separated axes.
    parts: Vec<Expr>,
    labels: Vec<String>,
    positions: BTreeMap<Option<String>, usize>,
}

impl Parser {
    pub(super) fn pivot(&mut self, depth: u8) -> Result<Term> {
        let source = self.source(depth)?;
        let source_inputs = self.inputs.len();
        let mut axes = vec![];
        if self.keyword("on") {
            loop {
                axes.push(self.pivot_axis()?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
        }
        let mut label = None;
        let measure = if self.keyword("using") {
            let function = self.peek().to_string();
            let count_star = self.at_keyword(0, "count")
                && matches!(
                    self.tokens.as_slice().get(2),
                    Some(Token::Mul | Token::RParen)
                );
            let agg = self.aggregate()?.ok_or("expected PIVOT aggregate")?;
            if agg.distinct
                || matches!(agg.kind, AggregateKind::Reduce(ref r) if !matches!(r, Reduction::Avg { .. }))
            {
                return Err("unsupported PIVOT aggregate".into());
            }
            label = self.alias()?;
            if axes.is_empty() && label.is_none() {
                label = Some(match &agg.arg {
                    _ if count_star => "count_star()".into(),
                    Expr::Column(_, name) => format!("{function}({name})"),
                    _ => "expr0".into(),
                });
            }
            Some(agg)
        } else if !axes.is_empty() {
            Some(Aggregate {
                kind: AggregateKind::Count,
                arg: Expr::Literal(Value::Int(1)),
                distinct: false,
            })
        } else {
            None
        };
        if !axes.is_empty() && self.inputs.len() != source_inputs {
            return Err("PIVOT expressions cannot contain subqueries".into());
        }
        let mut groups = vec![];
        if self.keyword("group") {
            self.require("by")?;
            let parens = self.eat(Token::LParen);
            loop {
                groups.push(self.ident()?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            if parens {
                self.expect(Token::RParen)?;
            }
        } else if measure.is_none() {
            return Err("PIVOT requires ON, USING or GROUP BY".into());
        }
        Ok(Term::Pivot(Box::new(Pivot {
            source,
            axes,
            measure,
            label,
            groups,
        })))
    }

    fn pivot_axis(&mut self) -> Result<Axis> {
        let mut parts = vec![];
        if self.eat(Token::LParen) {
            loop {
                parts.push(self.expr(0, 0)?);
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        } else {
            // A bare column followed by IN introduces pivot labels, not a predicate.
            let labels = self.at_keyword(1, "in")
                || (self.tokens.as_slice().get(1) == Some(&Token::Period)
                    && self.at_keyword(3, "in"));
            parts.push(self.expr(if labels { 5 } else { 0 }, 0)?);
        }
        let mut labels = vec![];
        let mut positions = BTreeMap::new();
        if self.keyword("in") {
            self.expect(Token::LParen)?;
            loop {
                let Expr::Literal(value) = self.expr(0, 0)? else {
                    return Err("expected literal in PIVOT IN".into());
                };
                let key = (value != Value::Null).then(|| value.to_string());
                if positions.insert(key, labels.len()).is_some() {
                    return Err("duplicate PIVOT value".into());
                }
                labels.push(self.alias()?.unwrap_or_else(|| value.to_string()));
                if !self.eat(Token::Comma) {
                    break;
                }
            }
            self.expect(Token::RParen)?;
        }
        Ok(Axis {
            parts,
            labels,
            positions,
        })
    }
}

fn tuple_field(value: Value) -> String {
    if let Value::Text(s) = &value
        && (s.is_empty()
            || s.eq_ignore_ascii_case("null")
            || s.trim() != s
            || s.contains(['"', '\'', '(', ')', ',', ':', '=', '[', '\\', ']', '{', '}']))
    {
        return format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
    }
    value.to_string()
}

impl Axis {
    fn key(&self, row: &[Value]) -> Result<Option<String>> {
        if let [part] = self.parts.as_slice() {
            let value = part.eval(row)?;
            return Ok((value != Value::Null).then(|| value.to_string()));
        }
        let values = self
            .parts
            .iter()
            .map(|x| x.eval(row).map(tuple_field))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(format!("({})", values.join(", "))))
    }

    fn discover(&mut self, rows: &[crate::Row]) -> Result<()> {
        if !self.labels.is_empty() {
            return Ok(());
        }
        // DuckDB discovers distinct non-NULL keys in VARCHAR order.
        for row in rows {
            if let Some(key) = self.key(row)? {
                self.positions.insert(Some(key), 0);
                if self.positions.len() >= COLUMN_LIMIT {
                    return Err("PIVOT column limit".into());
                }
            }
        }
        for (key, index) in &mut self.positions {
            *index = self.labels.len();
            self.labels.push(key.as_ref().unwrap().clone());
        }
        Ok(())
    }
}

impl Catalog {
    pub(super) fn pivot(&self, pivot: Pivot) -> Result<Table> {
        let Pivot {
            source,
            mut axes,
            mut measure,
            label,
            groups,
        } = pivot;
        // A skipped CTAS still needs the dynamic schema to bind outer references.
        // Read only the source for discovery; do not run the pivot aggregates.
        let discovery;
        let scope = if self.schema_only && axes.iter().any(|axis| axis.labels.is_empty()) {
            discovery = Catalog {
                schema_only: false,
                ..self.clone()
            };
            &discovery
        } else {
            self
        };
        let Input {
            names,
            columns,
            mut rows,
        } = scope.scan(source, &mut None, Destination::Read, vec![])?;
        // Derived inputs can retain integer values in DOUBLE columns. Normalize
        // before rendering keys, projecting groups or updating extrema.
        if let Cow::Owned(input) = &mut rows {
            for (i, ty) in columns.iter().enumerate() {
                if *ty == Type::Double {
                    for row in &mut *input {
                        row[i] = row[i].clone().cast(Type::Double)?;
                    }
                }
            }
        }
        let used = vec![Cell::new(false); names.len()];
        let bind = |expr: &mut Expr| -> Result<bool> {
            let references_column = Cell::new(false);
            expr.bind(&names, &columns)?;
            expr.all_nodes(&|node| {
                if let Expr::Slot(slot) = node {
                    references_column.set(true);
                    used[*slot].set(true);
                }
                true
            });
            Ok(references_column.get())
        };
        for axis in &mut axes {
            for part in &mut axis.parts {
                if !bind(part)? {
                    return Err("cannot pivot on a constant".into());
                }
            }
        }
        let mut initial = Value::Null;
        let mut ty = Type::Null;
        if let Some(agg) = &mut measure {
            bind(&mut agg.arg)?;
            ty = agg.bind_type(agg.arg.ty(&columns))?;
            if matches!(agg.kind, AggregateKind::Count) {
                initial = Value::BigInt(0);
            }
        }
        let slots: Vec<_> = if groups.is_empty() && !axes.is_empty() {
            (0..names.len()).filter(|&i| !used[i].get()).collect()
        } else {
            groups
                .iter()
                .map(|name| Binding::using_key(&names, name).map(|(_, slot)| slot))
                .collect::<Result<_>>()?
        };
        let mut data = Output::default();
        let mut types = vec![];
        for &slot in &slots {
            data.names.push(names[slot].name.clone());
            types.push(columns[slot]);
        }
        for axis in &mut axes {
            axis.discover(&rows)?;
        }
        let width = axes.iter().fold(usize::from(measure.is_some()), |n, a| {
            n.saturating_mul(a.labels.len())
        });
        if width >= COLUMN_LIMIT {
            return Err("PIVOT column limit".into());
        }
        for mut index in 0..width {
            let mut parts = vec![];
            for axis in axes.iter().rev() {
                parts.push(axis.labels[index % axis.labels.len()].as_str());
                index /= axis.labels.len();
            }
            parts.reverse();
            parts.extend(label.as_deref());
            data.names.push(parts.join("_").to_ascii_lowercase());
            types.push(ty);
        }
        let mut seen = HashMap::new();
        for name in &mut data.names {
            if seen.contains_key(name) {
                let base = name.clone();
                let mut suffix = seen[&base];
                while seen.contains_key(name) {
                    suffix += 1;
                    *name = format!("{base}_{suffix}");
                }
                seen.insert(base, suffix);
            }
            seen.insert(name.clone(), 0usize);
        }
        if types.is_empty() {
            return Err("empty PIVOT projection".into());
        }
        if self.schema_only {
            return Ok(Table { types, data });
        }
        let mut groups = HashMap::new();
        if slots.is_empty() {
            data.rows.push(vec![initial.clone(); width]);
            groups.insert(vec![], 0);
        }
        'rows: for row in rows.iter() {
            let key = slots
                .iter()
                .map(|&i| GroupKey::typed(&row[i], columns[i]))
                .collect::<Vec<_>>();
            let group = match groups.entry(key) {
                Entry::Occupied(e) => *e.get(),
                Entry::Vacant(e) => {
                    if (data.rows.len() + 1).saturating_mul(types.len()) > MAX_PRODUCT_ROWS {
                        return Err("PIVOT cell limit".into());
                    }
                    let mut output = slots.iter().map(|&i| row[i].clone()).collect::<Vec<_>>();
                    output.resize(types.len(), initial.clone());
                    data.rows.push(output);
                    *e.insert(data.rows.len() - 1)
                }
            };
            if width == 0 {
                continue;
            }
            let Some(agg) = &mut measure else { continue };
            // Keep groups even if no pivot column matches this row.
            let mut bucket = 0;
            for axis in &axes {
                let Some(position) = axis.positions.get(&axis.key(row)?) else {
                    continue 'rows;
                };
                bucket = bucket * axis.labels.len() + position;
            }
            let value = agg.arg.eval(row)?;
            if value != Value::Null {
                agg.update(
                    &mut data.rows[group][slots.len() + bucket],
                    value,
                    ty,
                    row,
                    group * width + bucket,
                )?;
            }
        }
        if let Some(agg) = measure {
            agg.finish_average(data.rows.iter_mut().flat_map(|row| &mut row[slots.len()..]));
        }
        Ok(Table { types, data })
    }
}

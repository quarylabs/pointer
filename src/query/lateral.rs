use super::{
    Expr, Input, Item, Join, Qualify, Query, Relation, Result, SelectAlias, Source, Term, Type,
    Value, Window, membership,
};
use crate::Row;
use std::borrow::Cow;

pub(super) struct Projection {
    rows: Vec<Vec<Expr>>,
    values_types: Option<Vec<Type>>,
    filter: Option<Expr>,
    windows: Vec<(usize, Window)>,
    qualify: Option<Box<Qualify>>,
    ranks: Vec<usize>,
}

fn output_name(item: &Item, slot: usize) -> String {
    match item {
        Item::Expression(_, Some(name))
        | Item::Window(_, Some(name))
        | Item::Expression(Expr::Column(_, name), None) => name.to_ascii_lowercase(),
        _ => format!("expr{slot}"),
    }
}

impl Source {
    // Only names are needed here. Leave unknown derived column names
    // conservative rather than evaluating a subquery to discover them.
    fn add_local_names(&self, catalog: &super::Catalog, scope: &mut Vec<crate::Binding>) -> bool {
        if self.range_needs_outer(scope) || matches!(self.relation, Relation::Lateral(_)) {
            return false;
        }
        if matches!(self.relation, Relation::Range(..)) {
            scope.push(self.range_binding());
            return true;
        }
        let mut names = self.columns.clone();
        if let Relation::Table(table) = &self.relation
            && let Some(stored) = catalog.tables.get(table)
        {
            names.extend(stored.table.data.names.iter().skip(names.len()).cloned());
        }
        scope.extend(
            names
                .into_iter()
                .enumerate()
                .map(|(i, name)| crate::Binding::new(self.qualifier().map(str::to_owned), name, i)),
        );
        true
    }

    pub(super) fn projection_needs_prefix(
        &self,
        catalog: &super::Catalog,
        query: &Query,
        prefix: &[crate::Binding],
        local: &[crate::Binding],
        condition: &super::Condition,
    ) -> bool {
        let external = |expr: &Expr| !expr.uses_only_local_columns(local);
        let names: Vec<_> = match query.terms.as_slice() {
            [Term::Values(rows)] => {
                if rows.iter().flatten().any(external) {
                    return true;
                }
                (0..rows[0].len()).map(|i| format!("col{i}")).collect()
            }
            [
                Term::Select {
                    items,
                    sources,
                    filter,
                    qualify,
                    ..
                },
            ] => {
                let mut scope = local.to_vec();
                for chain in sources {
                    if !chain.first.add_local_names(catalog, &mut scope) {
                        return true;
                    }
                    for (kind, right, on) in &chain.joins {
                        let width = scope.len();
                        if !right.add_local_names(catalog, &mut scope)
                            || matches!(on, super::Condition::On(expr) if !expr.uses_only_local_columns(&scope))
                        {
                            return true;
                        }
                        if matches!(kind, Join::Semi | Join::Anti) {
                            scope.truncate(width);
                        }
                    }
                }
                let external = |expr: &Expr| !expr.uses_only_local_columns(&scope);
                if filter.as_ref().is_some_and(external)
                    || qualify
                        .as_ref()
                        .is_some_and(|q| !q.depends_only_on(local, prefix, items))
                    || items.iter().any(|item| match item {
                        Item::Expression(expr, _) => external(expr),
                        Item::Window(w, _) => w.keys.iter().any(|k| external(&k.column)),
                        Item::Star | Item::QualifiedStar(_) if !sources.is_empty() => {
                            matches!(condition, super::Condition::On(_))
                        }
                        _ => true,
                    })
                {
                    return true;
                }
                items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| output_name(item, i))
                    .collect()
            }
            _ => return true,
        };
        let super::Condition::On(on) = condition else {
            return false;
        };
        let mut scope = local.to_vec();
        scope.extend(names.into_iter().enumerate().map(|(i, name)| {
            let name = self.columns.get(i).cloned().unwrap_or(name);
            crate::Binding::new(self.alias.clone(), name, i)
        }));
        !on.uses_only_local_columns(&scope)
    }
}

impl Input<'_> {
    pub(super) fn join_lateral(
        &mut self,
        catalog: &super::Catalog,
        root: &super::Catalog,
        outer: usize,
        kind: Join,
        source: Source,
        on: super::Condition,
    ) -> Result<()> {
        if !matches!(kind, Join::Cross | Join::Inner | Join::Left) {
            return Err("unsupported lateral join type".into());
        }
        let Relation::Lateral(query) = source.relation else {
            unreachable!()
        };
        let (plan, mut names, columns) = Projection::bind(query, self, outer, catalog, root)?;
        if source.columns.len() > names.len() {
            return Err("too many column aliases".into());
        }
        for (name, alias) in names.iter_mut().zip(source.columns) {
            *name = alias;
        }
        let right = Input {
            names: names
                .into_iter()
                .enumerate()
                .map(|(i, name)| crate::Binding::new(source.alias.clone(), name, i))
                .collect(),
            columns,
            rows: Cow::Owned(vec![]),
        };
        self.join(outer, kind, right, on, Some(plan))
    }
}

impl Projection {
    // Bind once, including for empty left inputs. A SELECT without FROM
    // has its own singleton window for each invocation, not one per join.
    fn bind(
        mut query: Query,
        left: &Input<'_>,
        outer: usize,
        catalog: &super::Catalog,
        root: &super::Catalog,
    ) -> Result<(super::Lateral, Vec<String>, Vec<Type>)> {
        if query.terms.len() != 1
            || !query.ctes.is_empty()
            || !query.inputs.is_empty()
            || !query.order.is_empty()
            || query.limit.is_some()
            || query.offset.is_some()
        {
            return Err("unsupported lateral query".into());
        }
        let mut plan = Self {
            rows: vec![],
            values_types: None,
            filter: None,
            windows: vec![],
            qualify: None,
            ranks: vec![],
        };
        let mut names = vec![];
        let mut types = vec![];
        let scope = left.join_names(outer);
        let bind = |expr: &mut Expr| expr.bind(&scope, &left.columns);
        match query.terms.pop().unwrap() {
            Term::Values(mut rows) => {
                types.resize(rows[0].len(), Type::Null);
                names.extend((0..types.len()).map(|i| format!("col{i}")));
                for row in &mut rows {
                    if row.len() != types.len() {
                        return Err("inconsistent VALUES width".into());
                    }
                    for (expr, ty) in row.iter_mut().zip(&mut types) {
                        bind(expr)?;
                        *ty = membership::values_type(*ty, expr, &left.columns);
                        if *ty == Type::Mixed {
                            return Err("incompatible VALUES input types".into());
                        }
                    }
                }
                plan.values_types = Some(types.clone());
                plan.rows = rows;
            }
            Term::Select {
                distinct: false,
                items,
                mut sources,
                filter,
                group: None,
                qualify: None,
            } if sources.len() == 1 => {
                return Self::bind_chain(
                    catalog,
                    root,
                    left,
                    outer,
                    sources.pop().unwrap(),
                    items,
                    filter,
                );
            }
            Term::Select {
                distinct: false,
                items,
                sources,
                mut filter,
                group: None,
                mut qualify,
            } if sources.is_empty() => {
                if let Some(predicate) = &mut filter {
                    bind(predicate)?;
                }
                plan.filter = filter;
                let mut exprs = vec![];
                let mut aliases = vec![];
                for (slot, item) in items.into_iter().enumerate() {
                    if let Item::Expression(_, Some(name)) | Item::Window(_, Some(name)) = &item {
                        aliases.push(SelectAlias {
                            name: name.to_ascii_lowercase(),
                            slot,
                            used: false,
                            volatile: matches!(&item, Item::Expression(x, _) if x.is_volatile()),
                        });
                    }
                    names.push(output_name(&item, slot));
                    match item {
                        Item::Expression(mut expr, _) => {
                            expr.bind_scope(&scope, &mut [], 0, left.columns.len(), &left.columns)?;
                            types.push(expr.ty(&left.columns));
                            exprs.push(expr);
                        }
                        Item::Window(mut window, _) => {
                            for key in &mut window.keys {
                                bind(&mut key.column)?;
                            }
                            plan.windows.push((slot, window));
                            plan.ranks.push(slot);
                            types.push(Type::Int);
                            exprs.push(Expr::Literal(Value::Null));
                        }
                        _ => return Err("unsupported lateral projection".into()),
                    }
                }
                if let Some(q) = &mut qualify {
                    if plan.windows.is_empty() && q.windows.is_empty() {
                        return Err("QUALIFY requires a window function".into());
                    }
                    q.bind(&scope, &mut aliases, &left.columns, &types)?;
                    for (i, window) in q.windows.drain(..).enumerate() {
                        plan.windows.push((exprs.len() + i, window));
                    }
                }
                for expr in &exprs {
                    expr.initialize_random();
                }
                plan.qualify = qualify;
                plan.rows.push(exprs);
            }
            _ => return Err("unsupported lateral query".into()),
        }
        Ok((super::Lateral::Projection(Box::new(plan)), names, types))
    }

    fn bind_chain(
        catalog: &super::Catalog,
        root: &super::Catalog,
        left: &Input<'_>,
        outer: usize,
        chain: super::FromItem,
        items: Vec<Item>,
        mut filter: Option<Expr>,
    ) -> Result<(super::Lateral, Vec<String>, Vec<Type>)> {
        let mut names = vec![];
        let mut types = vec![];
        // Carry an unbound row number through the inner joins. Equal
        // prefix rows must remain distinct, including for LEFT JOIN.
        let tag = left.columns.len();
        let mut input = Input {
            names: left.join_names(outer).into_owned(),
            columns: left.columns.clone(),
            rows: Cow::Owned(
                left.rows
                    .iter()
                    .enumerate()
                    .map(|(i, row)| {
                        let mut row = row.clone();
                        row.push(Value::Int(i as i32));
                        row
                    })
                    .collect(),
            ),
        };
        input.columns.push(Type::Int);
        let prefix = input.names.len();

        let schema;
        let catalog = if left.rows.is_empty() && !catalog.schema_only {
            schema = super::Catalog {
                schema_only: true,
                ..catalog.clone()
            };
            &schema
        } else {
            catalog
        };
        let input = catalog.scan_chain(root, Some(input), chain)?;
        let scope = input.join_names(prefix);
        if let Some(predicate) = &mut filter {
            predicate.bind(&scope, &input.columns)?;
        }
        let mut exprs = vec![];
        for item in items {
            let name = output_name(&item, exprs.len());
            match item {
                Item::Expression(mut expr, _) => {
                    expr.bind(&scope, &input.columns)?;
                    names.push(name);
                    types.push(expr.ty(&input.columns));
                    exprs.push(expr);
                }
                Item::Star | Item::QualifiedStar(_) => {
                    super::expand_star(
                        item,
                        &input.names[prefix..],
                        &input.columns,
                        &mut names,
                        &mut types,
                        &mut exprs,
                    )?;
                }
                _ => return Err("unsupported lateral projection".into()),
            }
        }
        let mut groups = vec![vec![]; left.rows.len()];
        for row in input.rows.iter() {
            if let Some(predicate) = &filter
                && !predicate.matches_filter(row, true)?
            {
                continue;
            }
            let Value::Int(index) = row[tag] else {
                unreachable!()
            };
            groups[index as usize].push(
                exprs
                    .iter()
                    .map(|expr| expr.eval(row))
                    .collect::<Result<Row>>()?,
            );
        }
        for group in &mut groups {
            super::Table::promote_wide_rows(&types, group)?;
        }
        Ok((super::Lateral::Groups(groups), names, types))
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn evaluate(&self, left: &Row, columns: &[Type]) -> Result<Vec<Row>> {
        if let Some(filter) = &self.filter
            && !filter.matches_filter(left, true)?
        {
            return Ok(vec![]);
        }
        if let Some(types) = &self.values_types {
            let mut rows = self
                .rows
                .iter()
                .map(|row| row.iter().map(|x| x.eval(left)).collect())
                .collect::<Result<Vec<Row>>>()?;
            super::coerce_input_rows(types, &mut rows, true)?;
            return Ok(rows);
        }
        let exprs = &self.rows[0];
        let project = |row: &[Value]| exprs.iter().map(|x| x.eval(row)).collect::<Result<Row>>();
        let mut rows = if self.qualify.is_some() {
            vec![vec![
                Value::Null;
                exprs.len() + self.windows.len() - self.ranks.len()
            ]]
        } else {
            vec![project(left)?]
        };
        for (slot, window) in &self.windows {
            window.apply(&[left], &mut rows, *slot, columns)?;
        }
        if let Some(q) = &self.qualify {
            q.filter(&[left], &mut rows, exprs, &self.ranks, project)?;
        }
        Ok(rows)
    }
}

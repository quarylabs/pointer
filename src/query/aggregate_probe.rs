use super::{
    Aggregate, AggregateKind, Catalog, Expr, FromItem, Item, Output, Parser, Projection, Result,
    Table, Term, Token, Value, membership,
};

type Reduction = (Aggregate, membership::Scalar);

pub(crate) struct Probe {
    reductions: Vec<Reduction>,
    comparison: Expr,
}

pub(crate) struct OuterReductions {
    depth: u8,
    filter: bool,
    reductions: Vec<Reduction>,
}

fn lift(reductions: &mut Vec<Reduction>, agg: Aggregate) -> Expr {
    let cell = membership::Scalar::default();
    reductions.push((agg, cell.clone()));
    Expr::Scalar(cell)
}

fn require_outer(agg: &Aggregate, sources: &[FromItem]) -> Result<()> {
    if !matches!(
        agg.kind,
        AggregateKind::Min | AggregateKind::Max | AggregateKind::Sum | AggregateKind::Count
    ) {
        return Err("unsupported outer aggregate".into());
    }
    let Expr::Column(Some(table), _) = &agg.arg else {
        return Err("expected qualified outer aggregate argument".into());
    };
    if sources.iter().any(|chain| {
        std::iter::once(&chain.first)
            .chain(chain.joins.iter().map(|(_, source, _)| source))
            .any(|source| source.qualifier() == Some(table))
    }) {
        return Err("expected outer aggregate, found local column".into());
    }
    Ok(())
}

impl Parser {
    fn starts_quantified(&self) -> bool {
        matches!(
            self.peek(),
            Token::Eq | Token::Neq | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq
        ) && (self.at_keyword(1, "any") || self.at_keyword(1, "all"))
    }

    pub(super) fn aggregate_item(&mut self, agg: Aggregate) -> Result<Item> {
        if self.starts_quantified() {
            let mut reductions = vec![];
            let probe = lift(&mut reductions, agg);
            return self.aggregate_comparison(probe, reductions);
        }
        if self.outer_depth > 0
            && matches!(
                self.peek(),
                Token::Plus | Token::Minus | Token::Mul | Token::Div
            )
        {
            let op = self.tokens.next().unwrap();
            let other = self.aggregate()?.ok_or("expected second aggregate")?;
            self.alias()?;
            return Ok(Item::AggregatePair(Box::new((agg, op, other))));
        }
        Ok(Item::Aggregate(agg, self.alias()?))
    }

    pub(super) fn scalar_item(&mut self) -> Result<Item> {
        self.expect(Token::LParen)?;
        let mut query = membership::ungroup(self.nested_input(0)?);
        // Only a global aggregate guarantees one scalar row. Keep its local
        // reduction in the subquery and evaluate the outer one in its own scope.
        if self.starts_quantified()
            && query.limit.is_none()
            && query.offset.is_none()
            && query.order.is_empty()
            && let [
                Term::Select {
                    items,
                    sources,
                    group: None,
                    qualify: None,
                    ..
                },
            ] = query.terms.as_mut_slice()
            && matches!(items.as_slice(), [Item::AggregatePair(_)])
        {
            let Some(Item::AggregatePair(pair)) = items.pop() else {
                unreachable!()
            };
            let (local, op, outer) = *pair;
            require_outer(&outer, sources)?;
            items.push(Item::Aggregate(local, None));
            let mut reductions = vec![];
            let probe = Expr::Binary(
                Box::new(self.scalar_query(query)),
                op,
                Box::new(lift(&mut reductions, outer)),
            );
            return self.aggregate_comparison(probe, reductions);
        }
        let probe = self.scalar_query(query);
        let expr = self.expr_tail(probe, 0, 0)?;
        Ok(Item::Expression(expr, self.alias()?))
    }

    fn aggregate_comparison(&mut self, probe: Expr, reductions: Vec<Reduction>) -> Result<Item> {
        let previous = self.outer_reductions.replace(OuterReductions {
            depth: self.query_depth + 1,
            filter: false,
            reductions,
        });
        let op = self.tokens.next().unwrap();
        let comparison = self.quantified(probe, op, 0)?;
        let reductions = std::mem::replace(&mut self.outer_reductions, previous)
            .unwrap()
            .reductions;
        Ok(Item::AggregateProbe(
            Box::new(Probe {
                reductions,
                comparison,
            }),
            self.alias()?,
        ))
    }

    // A grouped query increases parser depth but does not introduce a scope.
    pub(super) fn grouped_query(&mut self, depth: u8) -> Result<super::Query> {
        let Some(scope) = self.outer_reductions.as_mut().filter(|s| s.depth == depth) else {
            return self.query(depth + 1);
        };
        scope.depth += 1;
        let query = self.query(depth + 1)?;
        self.outer_reductions.as_mut().unwrap().depth -= 1;
        Ok(query)
    }

    pub(super) fn select_filter(&mut self, sources: &[FromItem]) -> Result<Option<Expr>> {
        let Some(scope) = self
            .outer_reductions
            .as_mut()
            .filter(|s| s.depth == self.query_depth)
        else {
            return self.filter();
        };
        let start = scope.reductions.len();
        scope.filter = true;
        let filter = self.filter()?;
        let scope = self.outer_reductions.as_mut().unwrap();
        scope.filter = false;
        for (agg, _) in &scope.reductions[start..] {
            require_outer(agg, sources)?;
        }
        Ok(filter)
    }

    pub(crate) fn outer_reduction(&mut self) -> Result<Option<Expr>> {
        if !self
            .outer_reductions
            .as_ref()
            .is_some_and(|s| s.filter && s.depth == self.query_depth)
            || !matches!(self.tokens.as_slice().get(1), Some(Token::LParen))
        {
            return Ok(None);
        }
        let mut scope = self.outer_reductions.take().unwrap();
        let expr = self
            .aggregate()?
            .map(|agg| lift(&mut scope.reductions, agg));
        self.outer_reductions = Some(scope);
        Ok(expr)
    }
}

impl Probe {
    pub(super) fn evaluate(
        mut self,
        catalog: &Catalog,
        sources: Vec<FromItem>,
        filter: Option<Expr>,
        alias: Option<String>,
        unused: bool,
    ) -> Result<Table> {
        let (items, cells): (Vec<_>, Vec<_>) = self
            .reductions
            .into_iter()
            .map(|(agg, cell)| (Item::Aggregate(agg, None), cell))
            .unzip();
        let table = catalog.select(
            items,
            sources,
            filter,
            None,
            None,
            if unused {
                Projection::Exists(&[])
            } else {
                Projection::All {
                    prior_rows: 0,
                    order: &mut [],
                }
            },
        )?;
        let mut values = table.data.rows.into_iter().flatten();
        for (cell, ty) in cells.into_iter().zip(table.types) {
            cell.set((ty, values.next().unwrap_or(Value::Null)))
                .map_err(|_| "repeated aggregate input")?;
        }
        self.comparison.bind(&[], &[])?;
        let mut data = Output::default();
        data.names
            .push(alias.map_or_else(|| "expr0".into(), |name| name.to_ascii_lowercase()));
        if !catalog.schema_only {
            data.rows.push(vec![if unused {
                Value::Null
            } else {
                self.comparison.eval(&[])?
            }]);
        }
        Ok(Table {
            types: vec![self.comparison.ty(&[])],
            data,
        })
    }
}

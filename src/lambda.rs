use super::{Binding, Expr, Parser, Result, Token, Type, Value, list::Budget, query::SelectAlias};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Op {
    Reduce,
    Transform,
}

#[derive(Clone)]
pub(super) struct ListLambda {
    op: Op,
    list: Expr,
    params: Vec<String>,
    body: Expr,
    seed: Option<Expr>,
    pub(super) ty: Type,
    width: usize,
}

impl Parser {
    pub(super) fn list_lambda(&mut self, depth: u8, op: Op) -> Result<Expr> {
        let list = self.expr(0, depth)?;
        self.expect(Token::Comma)?;
        self.require("lambda")?;
        let mut params = vec![self.ident()?];
        if op == Op::Reduce {
            self.expect(Token::Comma)?;
            params.push(self.ident()?);
        }
        if self.eat(Token::Comma) {
            params.push(self.ident()?);
        }
        if params
            .iter()
            .enumerate()
            .any(|(i, p)| params[..i].contains(p))
        {
            return Err("duplicate lambda parameter".into());
        }
        self.expect(Token::Colon)?;
        // Widening an accumulator can require binding its entire body twice.
        if self.lambda_depth >= 8 {
            return Err("lambda nesting limit".into());
        }
        self.lambda_depth += 1;
        // QUALIFY windows bind outside the lambda and cannot see its parameters.
        let windows = self.qualify_windows.take();
        let body = self.expr(0, depth);
        self.qualify_windows = windows;
        self.lambda_depth -= 1;
        let body = body?;
        let seed = (op == Op::Reduce && self.eat(Token::Comma))
            .then(|| self.expr(0, depth))
            .transpose()?;
        self.expect(Token::RParen)?;
        Ok(Expr::ListLambda(Box::new(ListLambda {
            op,
            list,
            params,
            body,
            seed,
            ty: Type::Null,
            width: 0,
        })))
    }
}

impl ListLambda {
    pub(super) fn depends_only_on(&self, allowed: &dyn Fn(usize) -> bool) -> bool {
        self.list.depends_only_on(allowed)
            && self
                .seed
                .as_ref()
                .is_none_or(|seed| seed.depends_only_on(allowed))
            && self
                .body
                .depends_only_on(&|i| i >= self.width || allowed(i))
    }

    pub(super) fn bind(
        &mut self,
        names: &[Binding],
        aliases: &mut [SelectAlias],
        offset: usize,
        input_width: usize,
        columns: &[Type],
    ) -> Result<()> {
        self.list
            .bind_scope(names, aliases, offset, input_width, columns)?;
        let list = self.list.ty(columns);
        let child = if list == Type::Null {
            Type::Null
        } else {
            list.child()?
        };
        let initial = if let Some(seed) = &mut self.seed {
            seed.bind_scope(names, aliases, offset, input_width, columns)?;
            seed.ty(columns)
        } else {
            child
        };

        // Keep qualified captures visible even when a parameter shadows a column.
        self.width = columns.len();
        let mut scope = names.to_vec();
        for binding in &mut scope {
            if self.params.contains(&binding.name) {
                binding.visible = None;
            }
        }
        let mut types = columns.to_vec();
        for (name, ty) in self.params.iter().zip(
            (self.op == Op::Reduce)
                .then_some(initial)
                .into_iter()
                .chain([child, Type::BigInt]),
        ) {
            scope.push(Binding::new(None, name.clone(), types.len() - offset));
            types.push(ty);
        }
        if self.op == Op::Transform {
            self.body
                .bind_scope(&scope, aliases, offset, input_width, &types)?;
            self.ty = if list == Type::Null {
                Type::Null
            } else {
                self.body.ty(&types).list()
            };
            if self.ty == Type::Mixed {
                return Err("invalid list result type or depth".into());
            }
            return Ok(());
        }
        let mut first = self.body.clone();
        first.bind_scope(&scope, aliases, offset, input_width, &types)?;
        let accumulator = initial.common(first.ty(&types));
        if accumulator == Type::Mixed {
            return Err("incompatible accumulator and lambda result types".into());
        }
        if accumulator == initial {
            self.body = first;
        } else {
            types[self.width] = accumulator;
            self.body
                .bind_scope(&scope, aliases, offset, input_width, &types)?;
        }
        self.ty = if list == Type::Null {
            Type::Null
        } else {
            accumulator
        };
        Ok(())
    }

    pub(super) fn eval(&self, row: &[Value]) -> Result<Value> {
        let list = match self.list.eval(row)? {
            Value::Null => return Ok(Value::Null),
            Value::List(list) => list,
            _ => return Err("expected list".into()),
        };
        let mut items = list.as_slice().iter().enumerate();
        // Constant folding can evaluate without an input row.
        let mut frame = row.to_vec();
        frame.resize(self.width, Value::Null);
        let mut apply = |acc: Option<Value>, item: &Value, i: usize| {
            frame.truncate(self.width);
            frame.extend(acc);
            frame.push(item.clone());
            if frame.len() < self.width + self.params.len() {
                frame.push(Value::BigInt(i as i64 + 1));
            }
            self.body.eval(&frame)
        };
        if self.op == Op::Transform {
            let mut budget = Budget::default();
            let mut values = Vec::new();
            for (i, item) in items {
                let value = apply(None, item, i)?;
                budget.charge(&value)?;
                values.push(value);
            }
            return super::List::build(self.ty, values);
        }
        let initial = match &self.seed {
            Some(seed) => seed.eval(row)?,
            None => items
                .next()
                .ok_or("Cannot perform list_reduce on an empty input list")?
                .1
                .clone(),
        };
        let mut acc = initial.cast(self.ty)?;
        for (i, item) in items {
            acc = apply(Some(acc), item, i)?.cast(self.ty)?;
            Budget::default().charge(&acc)?;
        }
        Ok(acc)
    }
}

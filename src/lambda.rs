use super::{Binding, Expr, Parser, Result, Token, Type, Value, list::Budget, query::SelectAlias};

impl super::Session {
    pub(super) fn lambda_syntax(&self) -> String {
        self.lambda_syntax
            .clone()
            .or_else(|| self.committed.lock().unwrap().lambda_syntax.clone())
            .unwrap_or_else(|| "DEFAULT".into())
    }
}

pub(super) fn syntax_value(mut expr: Expr) -> Result<String> {
    let Value::Text(value) = expr.eval_constant()? else {
        return Err("lambda_syntax requires a non-null string".into());
    };
    match value.to_ascii_uppercase().as_str() {
        "DEFAULT" | "ENABLE_SINGLE_ARROW" | "DISABLE_SINGLE_ARROW" => Ok(value),
        _ => Err("invalid lambda_syntax".into()),
    }
}

pub(super) fn check_arrow(mode: &str) -> Result<()> {
    if !mode.eq_ignore_ascii_case("ENABLE_SINGLE_ARROW") {
        return Err("Deprecated lambda arrow (->) detected. Use lambda x: expression or SET lambda_syntax='ENABLE_SINGLE_ARROW'".into());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Op {
    Reduce,
    Transform,
    Filter,
}

#[derive(Clone)]
pub(super) struct ListLambda {
    op: Op,
    list: Expr,
    params: Vec<String>,
    body: Expr,
    seed: Option<Expr>,
    predicate: Option<Expr>,
    pub(super) ty: Type,
    width: usize,
}

impl Parser {
    // The leading expression needs lambda scope before we consume FOR.
    pub(super) fn is_comprehension(&self) -> bool {
        let tokens = self.tokens.as_slice();
        let mut nesting = 0;
        for (i, token) in tokens.iter().enumerate() {
            match token {
                Token::LBracket | Token::LParen => nesting += 1,
                Token::RBracket | Token::RParen if nesting == 0 => break,
                Token::RBracket | Token::RParen => nesting -= 1,
                Token::Comma if nesting == 0 => break,
                _ if nesting == 0
                    && i > 0
                    && tokens[i - 1] != Token::Period
                    && self.at_keyword(i, "for") =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    pub(super) fn comprehension(&mut self, depth: u8) -> Result<Expr> {
        let body = self.lambda_body(depth)?;
        self.require("for")?;
        let params = self.lambda_params(Op::Transform)?;
        self.require("in")?;
        let list = self.expr(0, depth)?;
        let predicate = self
            .keyword("if")
            .then(|| self.lambda_body(depth))
            .transpose()?;
        self.expect(Token::RBracket)?;
        Ok(ListLambda::expression(
            Op::Transform,
            list,
            params,
            body,
            None,
            predicate,
        ))
    }

    fn lambda_params(&mut self, op: Op) -> Result<Vec<String>> {
        let mut params = vec![];
        loop {
            params.push(
                self.unreserved_ident()?
                    .ok_or("expected lambda parameter")?,
            );
            if !self.eat(Token::Comma) || matches!(self.peek(), Token::Colon | Token::RParen) {
                break;
            }
            if params.len() == 3 {
                return Err("too many lambda parameters".into());
            }
        }
        let min = if op == Op::Reduce { 2 } else { 1 };
        if !(min..=min + 1).contains(&params.len()) {
            return Err("wrong number of lambda parameters".into());
        }
        if params
            .iter()
            .enumerate()
            .any(|(i, p)| params[..i].contains(p))
        {
            return Err("duplicate lambda parameter".into());
        }
        Ok(params)
    }

    fn lambda_body(&mut self, depth: u8) -> Result<Expr> {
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
        body
    }

    pub(super) fn list_lambda(&mut self, depth: u8, op: Op) -> Result<Expr> {
        let list = self.expr(0, depth)?;
        self.expect(Token::Comma)?;
        // Only the lambda argument can introduce an arrow. Parentheses may
        // enclose either its parameters or the entire lambda expression.
        let mut wrappers = 0;
        while self.eat(Token::LParen) {
            wrappers += 1;
        }
        let modern = self.keyword("lambda");
        let params = self.lambda_params(op)?;
        if modern {
            self.expect(Token::Colon)?;
        } else {
            let mut grouped = false;
            while wrappers > 0 && self.eat(Token::RParen) {
                grouped = true;
                wrappers -= 1;
            }
            if !grouped && params.len() > 1 {
                return Err("arrow parameter list requires parentheses".into());
            }
            self.expect(Token::Arrow)?;
            self.lookups.push(super::variables::Lookup::Arrow);
        }
        let body = self.lambda_body(depth)?;
        for _ in 0..wrappers {
            self.expect(Token::RParen)?;
        }
        let seed = (op == Op::Reduce && self.eat(Token::Comma))
            .then(|| self.expr(0, depth))
            .transpose()?;
        self.expect(Token::RParen)?;
        Ok(ListLambda::expression(op, list, params, body, seed, None))
    }
}

fn predicate_value(expr: &Expr, row: &[Value]) -> Result<Option<bool>> {
    // DuckDB evaluates both operands of a list predicate, including guarded errors.
    match expr {
        Expr::Not(x) => return Ok(predicate_value(x, row)?.map(|v| !v)),
        Expr::And(l, r) | Expr::Or(l, r) => {
            let left = predicate_value(l, row)?;
            let right = predicate_value(r, row)?;
            let decisive = matches!(expr, Expr::Or(..));
            return Ok(if left == Some(decisive) || right == Some(decisive) {
                Some(decisive)
            } else {
                left.and(right)
            });
        }
        _ => {}
    }
    let value = expr.eval(row)?;
    if value == Value::Null {
        return Ok(None);
    }
    filter_matches(value).map(Some)
}

fn filter_matches(value: Value) -> Result<bool> {
    match value {
        Value::Bool(b) => Ok(b),
        Value::Text(s) => match s.to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "on" | "1" => Ok(true),
            "false" | "f" | "no" | "n" | "off" | "0" => Ok(false),
            _ => Err("expected boolean filter".into()),
        },
        Value::Decimal(_) => Ok(value.cast(Type::Bool)? == Value::Bool(true)),
        Value::BigNum(_) => Err("expected boolean filter".into()),
        _ => Ok(value.real()? != 0.0),
    }
}

impl ListLambda {
    fn expression(
        op: Op,
        list: Expr,
        params: Vec<String>,
        body: Expr,
        seed: Option<Expr>,
        predicate: Option<Expr>,
    ) -> Expr {
        Expr::ListLambda(Box::new(Self {
            op,
            list,
            params,
            body,
            seed,
            predicate,
            ty: Type::Null,
            width: 0,
        }))
    }

    pub(super) fn depends_only_on(&self, allowed: &dyn Fn(usize) -> bool) -> bool {
        self.list.depends_only_on(allowed)
            && self
                .seed
                .as_ref()
                .is_none_or(|seed| seed.depends_only_on(allowed))
            && self
                .predicate
                .as_ref()
                .is_none_or(|p| p.depends_only_on(&|i| i >= self.width || allowed(i)))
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
        if self.op != Op::Reduce {
            if let Some(predicate) = &mut self.predicate {
                predicate.bind_scope(&scope, aliases, offset, input_width, &types)?;
            }
            self.body
                .bind_scope(&scope, aliases, offset, input_width, &types)?;
            self.ty = if list == Type::Null || self.op == Op::Filter {
                list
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
        let fill = |frame: &mut Vec<Value>, acc: Option<Value>, item: &Value, i: usize| {
            frame.truncate(self.width);
            frame.extend(acc);
            frame.push(item.clone());
            if frame.len() < self.width + self.params.len() {
                frame.push(Value::BigInt(i as i64 + 1));
            }
        };
        if self.op != Op::Reduce {
            let mut budget = Budget::default();
            let mut values = Vec::new();
            for (i, item) in items {
                fill(&mut frame, None, item, i);
                let predicate = if self.op == Op::Filter {
                    Some(&self.body)
                } else {
                    self.predicate.as_ref()
                };
                if let Some(predicate) = predicate
                    && predicate_value(predicate, &frame)? != Some(true)
                {
                    continue;
                }
                let value = if self.op == Op::Filter {
                    item.clone()
                } else {
                    self.body.eval(&frame)?
                };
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
            fill(&mut frame, Some(acc), item, i);
            acc = self.body.eval(&frame)?.cast(self.ty)?;
            Budget::default().charge(&acc)?;
        }
        Ok(acc)
    }
}

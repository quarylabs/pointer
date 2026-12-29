use super::{Expr, Parser, Result, Token, Type, Value};

#[derive(Clone)]
pub(super) struct Case {
    operand: Option<Expr>,
    arms: Vec<Arm>,
    fallback: Expr,
    pub ty: Type,
}

#[derive(Clone)]
struct Arm {
    tests: Vec<(Token, Expr)>,
    result: Expr,
}

fn constant_condition(operand: Option<&Expr>, op: &Token, test: &Expr) -> Option<bool> {
    match (operand, test) {
        (None, Expr::Literal(_)) => test.matches_filter(&[], true).ok(),
        (None, Expr::Binary(l, _, r))
            if matches!((&**l, &**r), (Expr::Literal(_), Expr::Literal(_))) =>
        {
            test.matches_filter(&[], true).ok()
        }
        (Some(Expr::Literal(l)), Expr::Literal(r)) => l
            .clone()
            .binary(op, r.clone())
            .ok()
            .map(|v| v == Value::Bool(true)),
        _ => None,
    }
}

impl Parser {
    // Constant CASE arms can discard scalar results, but their queries still
    // bind and evaluate predicates. Row-dependent conditions cannot do this.
    fn branch(&mut self, depth: u8, unused: bool) -> Result<Expr> {
        let start = self.inputs.len();
        let result = self.expr(0, depth)?;
        if unused {
            for input in &mut self.inputs[start..] {
                input.unused = true;
            }
        }
        Ok(result)
    }

    pub(super) fn case_expr(&mut self, depth: u8) -> Result<Expr> {
        let operand = if self.keyword("when") {
            None
        } else {
            let value = self.expr(0, depth)?;
            self.require("when")?;
            Some(value)
        };
        let mut arms = vec![];
        let mut done = false;
        loop {
            let mut tests = vec![];
            loop {
                let op = if operand.is_some()
                    && matches!(
                        self.peek(),
                        Token::Lt
                            | Token::LtEq
                            | Token::Gt
                            | Token::GtEq
                            | Token::Eq
                            | Token::Neq
                            | Token::DoubleEq
                    ) {
                    match self.tokens.next().unwrap() {
                        Token::DoubleEq => Token::Eq,
                        op => op,
                    }
                } else {
                    Token::Eq
                };
                tests.push((op, self.expr(0, depth)?));
                if operand.is_none() || !self.eat(Token::Comma) {
                    break;
                }
            }
            self.require("then")?;
            let mut conditions = tests
                .iter()
                .map(|(op, test)| constant_condition(operand.as_ref(), op, test));
            let unused = done || conditions.clone().all(|x| x == Some(false));
            done |= conditions.any(|x| x == Some(true));
            arms.push(Arm {
                tests,
                result: self.branch(depth, unused)?,
            });
            if !self.keyword("when") {
                break;
            }
        }
        let fallback = if self.keyword("else") {
            self.branch(depth, done)?
        } else {
            Expr::Literal(Value::Null)
        };
        self.require("end")?;
        Ok(Expr::Case(Box::new(Case {
            operand,
            arms,
            fallback,
            ty: Type::Null,
        })))
    }

    pub(super) fn conditional_call(&mut self, depth: u8) -> Result<Expr> {
        let name = self.ident()?;
        self.expect(Token::LParen)?;
        let first = self.expr(0, depth)?;
        let expr = match name.as_str() {
            "if" => {
                self.expect(Token::Comma)?;
                let condition = constant_condition(None, &Token::Eq, &first);
                let result = self.branch(depth, condition == Some(false))?;
                self.expect(Token::Comma)?;
                let fallback = self.branch(depth, condition == Some(true))?;
                Expr::Case(Box::new(Case {
                    operand: None,
                    arms: vec![Arm {
                        tests: vec![(Token::Eq, first)],
                        result,
                    }],
                    fallback,
                    ty: Type::Null,
                }))
            }
            "nullif" | "ifnull" => {
                self.expect(Token::Comma)?;
                let second = self.expr(0, depth)?;
                if name == "nullif" {
                    Expr::NullIf(Box::new(first), Box::new(second))
                } else {
                    Expr::Coalesce(vec![first, second], Type::Null)
                }
            }
            "coalesce" => {
                let mut args = vec![first];
                while self.eat(Token::Comma) {
                    args.push(self.expr(0, depth)?);
                }
                Expr::Coalesce(args, Type::Null)
            }
            _ => unreachable!(),
        };
        self.expect(Token::RParen)?;
        Ok(expr)
    }
}

pub(super) fn result_type<'a>(
    args: impl Iterator<Item = &'a Expr>,
    columns: &[Type],
) -> Result<Type> {
    let ty = args.fold(Type::Null, |ty, x| ty.common(x.ty(columns)));
    if ty == Type::Mixed {
        return Err("incompatible conditional result types".into());
    }
    Ok(ty)
}

impl Case {
    pub(super) fn default_sql(&self) -> Result<String> {
        let mut sql = String::from("CASE");
        if let Some(operand) = &self.operand {
            sql.push(' ');
            sql.push_str(&operand.default_sql()?);
        }
        for arm in &self.arms {
            sql.push_str(" WHEN ");
            for (i, (op, test)) in arm.tests.iter().enumerate() {
                if i != 0 {
                    sql.push_str(", ");
                }
                if *op != Token::Eq {
                    sql.push_str(&format!("{op} "));
                }
                sql.push_str(&test.default_sql()?);
            }
            sql.push_str(" THEN ");
            sql.push_str(&arm.result.default_sql()?);
        }
        Ok(format!("{sql} ELSE {} END", self.fallback.default_sql()?))
    }

    pub(super) fn bind(
        &mut self,
        mut bind: impl FnMut(&mut Expr) -> Result<()>,
        columns: &[Type],
    ) -> Result<()> {
        if let Some(x) = &mut self.operand {
            bind(x)?;
        }
        for arm in &mut self.arms {
            for (_, test) in &mut arm.tests {
                bind(test)?;
            }
            bind(&mut arm.result)?;
        }
        bind(&mut self.fallback)?;
        self.ty = result_type(
            self.arms.iter().map(|a| &a.result).chain([&self.fallback]),
            columns,
        )?;
        Ok(())
    }

    pub(super) fn slots_match(&self, allowed: Option<&dyn Fn(usize) -> bool>) -> bool {
        self.operand.as_ref().is_none_or(|x| x.slots_match(allowed))
            && self.fallback.slots_match(allowed)
            && self.arms.iter().all(|a| {
                a.result.slots_match(allowed) && a.tests.iter().all(|(_, x)| x.slots_match(allowed))
            })
    }

    pub(super) fn eval(&self, row: &[Value]) -> Result<Value> {
        let operand = self.operand.as_ref().map(|x| x.eval(row)).transpose()?;
        for arm in &self.arms {
            for (op, test) in &arm.tests {
                let matches = if let Some(value) = &operand {
                    value.clone().binary(op, test.eval(row)?)? == Value::Bool(true)
                } else {
                    test.matches_filter(row, true)?
                };
                if matches {
                    return arm.result.eval(row)?.cast(self.ty);
                }
            }
        }
        self.fallback.eval(row)?.cast(self.ty)
    }
}

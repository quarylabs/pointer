use super::{Expr, Parser, Result, Token, Type, Value};

pub(super) struct Case {
    operand: Option<Expr>,
    arms: Vec<Arm>,
    fallback: Expr,
    pub ty: Type,
}

struct Arm {
    tests: Vec<(Token, Expr)>,
    result: Expr,
}

impl Parser {
    pub(super) fn case_expr(&mut self, depth: u8) -> Result<Expr> {
        let operand = if self.keyword("when") {
            None
        } else {
            let value = self.expr(0, depth)?;
            self.require("when")?;
            Some(value)
        };
        let mut arms = vec![];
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
            arms.push(Arm {
                tests,
                result: self.expr(0, depth)?,
            });
            if !self.keyword("when") {
                break;
            }
        }
        let fallback = if self.keyword("else") {
            self.expr(0, depth)?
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
                let result = self.expr(0, depth)?;
                self.expect(Token::Comma)?;
                let fallback = self.expr(0, depth)?;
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
    args: impl Iterator<Item = &'a Expr> + Clone,
    columns: &[Type],
) -> Result<Type> {
    // Only bare strings adopt temporal types. Cast the selected arm at evaluation time.
    let temporal = args.clone().any(|x| x.ty(columns).temporal());
    let args = args.filter(|x| !temporal || !matches!(x, Expr::Literal(Value::Text(_))));
    let ty = args.fold(Type::Null, |ty, x| ty.common(x.ty(columns)));
    if ty == Type::Mixed {
        return Err("incompatible conditional result types".into());
    }
    Ok(ty)
}

impl Case {
    pub(super) fn bind_with_rows(
        &mut self,
        names: &[(Option<String>, String)],
        columns: &[Type],
        rows: Option<&[crate::Row]>,
    ) -> Result<()> {
        if let Some(x) = &mut self.operand {
            x.bind_with_rows(names, columns, rows)?;
        }
        for arm in &mut self.arms {
            for (_, test) in &mut arm.tests {
                test.bind_with_rows(names, columns, rows)?;
            }
            arm.result.bind_with_rows(names, columns, rows)?;
        }
        self.fallback.bind_with_rows(names, columns, rows)?;
        let results = self.arms.iter().map(|a| &a.result);
        // Nested field order starts with ELSE. Preserve scalar promotion order.
        self.ty = if self.fallback.ty(columns).depth() > 0 {
            result_type(std::iter::once(&self.fallback).chain(results), columns)?
        } else {
            result_type(results.chain([&self.fallback]), columns)?
        };
        Ok(())
    }

    pub(super) fn depends_only_on(&self, slot: usize) -> bool {
        self.operand
            .as_ref()
            .is_none_or(|x| x.depends_only_on(slot))
            && self.fallback.depends_only_on(slot)
            && self.arms.iter().all(|a| {
                a.result.depends_only_on(slot)
                    && a.tests.iter().all(|(_, x)| x.depends_only_on(slot))
            })
    }

    pub(super) fn eval(&self, row: &[Value]) -> Result<Value> {
        let operand = self.operand.as_ref().map(|x| x.eval(row)).transpose()?;
        for arm in &self.arms {
            for (op, test) in &arm.tests {
                let matches = if let Some(value) = &operand {
                    value.binary(op, &test.eval(row)?)? == Value::Bool(true)
                } else {
                    test.matches_filter(row, true)?
                };
                if matches {
                    return arm.result.eval(row)?.cast_to(&self.ty);
                }
            }
        }
        self.fallback.eval(row)?.cast_to(&self.ty)
    }
}

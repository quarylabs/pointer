use super::{Collation, Expr, Parser, Result, Token, Type, Value};

pub(super) struct Case {
    operand: Option<Expr>,
    arms: Vec<Arm>,
    fallback: Expr,
    pub ty: Type,
}

struct Arm {
    tests: Vec<(Token, Expr, Collation)>,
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
                tests.push((op, self.expr(0, depth)?, Collation::Binary));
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
                        tests: vec![(Token::Eq, first, Collation::Binary)],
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
                    Expr::NullIf(Box::new(first), Box::new(second), Collation::Binary)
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
    let ty = args
        .map(|x| super::InferredType::of(x, columns))
        .reduce(super::InferredType::combine)
        .unwrap_or(super::InferredType::Typed(Type::Null))
        .resolve();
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
            for (i, (op, test, _)) in arm.tests.iter().enumerate() {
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
            for (_, test, c) in &mut arm.tests {
                bind(test)?;
                if let Some(x) = &self.operand {
                    *c = Collation::resolve([x.ty(columns), test.ty(columns)])?;
                }
            }
            bind(&mut arm.result)?;
        }
        bind(&mut self.fallback)?;
        self.ty = result_type(
            std::iter::once(&self.fallback).chain(self.arms.iter().map(|a| &a.result)),
            columns,
        )?;
        Ok(())
    }

    pub(super) fn depends_only_on(&self, key: Option<&Expr>) -> bool {
        self.operand.as_ref().is_none_or(|x| x.depends_only_on(key))
            && self.fallback.depends_only_on(key)
            && self.arms.iter().all(|a| {
                a.result.depends_only_on(key)
                    && a.tests.iter().all(|(_, x, _)| x.depends_only_on(key))
            })
    }

    pub(super) fn eval(&self, row: &[Value]) -> Result<Value> {
        let operand = self.operand.as_ref().map(|x| x.eval(row)).transpose()?;
        for arm in &self.arms {
            for (op, test, c) in &arm.tests {
                let matches = if let Some(value) = &operand {
                    let other = test.eval(row)?;
                    let result = if *c == Collation::Binary {
                        value.binary(op, &other)?
                    } else {
                        c.key(value.clone()).binary(op, &c.key(other))?
                    };
                    result == Value::Bool(true)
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

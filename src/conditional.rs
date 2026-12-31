use super::{Collation, Expr, Parser, Result, Token, Type, Value};

#[derive(Clone)]
pub(super) struct Case {
    operand: Option<Expr>,
    arms: Vec<Arm>,
    fallback: Expr,
    pub ty: Type,
}

#[derive(Clone)]
struct Arm {
    tests: Vec<(Token, Expr, Collation)>,
    result: Expr,
}

impl Expr {
    pub(super) fn literal_expression(&self) -> bool {
        match self {
            Self::Literal(_) => true,
            Self::Cast(x, _) | Self::Abs(x) | Self::Neg(x) | Self::Not(x) | Self::IsNull(x, _) => {
                x.literal_expression()
            }
            Self::Binary(l, _, r) | Self::NullIf(l, r, _) => {
                l.literal_expression() && r.literal_expression()
            }
            _ => false,
        }
    }

    // Bind a private copy for pruning: the original still needs its normal
    // binding pass, and unbound comparisons and NULLIF lack collation keys.
    fn literal_copy(&self) -> Option<Self> {
        Some(match self {
            Self::Literal(v) => Self::Literal(v.clone()),
            Self::Cast(x, ty) => Self::Cast(Box::new(x.literal_copy()?), *ty),
            Self::Collate(x, c, name) => {
                Self::Collate(Box::new(x.literal_copy()?), *c, name.clone())
            }
            Self::Abs(x) => Self::Abs(Box::new(x.literal_copy()?)),
            Self::Neg(x) => Self::Neg(Box::new(x.literal_copy()?)),
            Self::Not(x) => Self::Not(Box::new(x.literal_copy()?)),
            Self::IsNull(x, negated) => Self::IsNull(Box::new(x.literal_copy()?), *negated),
            Self::Binary(l, op, r) => Self::Binary(
                Box::new(l.literal_copy()?),
                op.clone(),
                Box::new(r.literal_copy()?),
            ),
            Self::NullIf(l, r, c) => {
                Self::NullIf(Box::new(l.literal_copy()?), Box::new(r.literal_copy()?), *c)
            }
            _ => return None,
        })
    }

    pub(super) fn literal_value(&self) -> Option<Value> {
        self.literal_copy()?.eval_constant().ok()
    }

    fn known_non_null(&self) -> bool {
        self.literal_value().is_some_and(|v| v != Value::Null)
    }

    pub(super) fn constant_filter(&self) -> Option<bool> {
        let mut filter = self.literal_copy()?;
        filter.bind(&[], &[]).ok()?;
        filter.matches_filter(&[], true).ok()
    }
}

fn constant_condition(operand: Option<&Expr>, op: &Token, test: &Expr) -> Option<bool> {
    let Some(left) = operand else {
        return test.constant_filter();
    };
    let (a, b) = (left.literal_value()?, test.literal_value()?);
    let c = Collation::resolve([left.ty(&[]), test.ty(&[])]).ok()?;
    Some(c.key(a).binary(op, &c.key(b)).ok()? == Value::Bool(true))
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
                tests.push((op, self.expr(0, depth)?, Collation::Binary));
                if operand.is_none() || !self.eat(Token::Comma) {
                    break;
                }
            }
            self.require("then")?;
            let mut conditions = tests
                .iter()
                .map(|(op, test, _)| constant_condition(operand.as_ref(), op, test));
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

    fn coalesce(&mut self, first: Expr, depth: u8, pair: bool) -> Result<Expr> {
        let mut args = vec![first];
        let mut pending = vec![];
        let mut unused = args[0].known_non_null();
        while self.eat(Token::Comma) {
            let start = self.inputs.len();
            let arg = self.expr(0, depth)?;
            if unused && start < self.inputs.len() {
                pending.push((args.len(), start..self.inputs.len()));
            }
            unused |= arg.known_non_null();
            args.push(arg);
            if pair {
                break;
            }
        }
        if pair && args.len() != 2 {
            return Err("expected two arguments to ifnull".into());
        }
        for (index, inputs) in pending {
            super::membership::Input::prune_coalesce(&mut self.inputs, inputs, &args, index);
        }
        Ok(Expr::Coalesce(args, Type::Null))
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
                        tests: vec![(Token::Eq, first, Collation::Binary)],
                        result,
                    }],
                    fallback,
                    ty: Type::Null,
                }))
            }
            "nullif" => {
                self.expect(Token::Comma)?;
                Expr::NullIf(
                    Box::new(first),
                    Box::new(self.expr(0, depth)?),
                    Collation::Binary,
                )
            }
            "coalesce" | "ifnull" => self.coalesce(first, depth, name == "ifnull")?,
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
    pub(super) fn results(&self) -> impl Iterator<Item = &Expr> {
        std::iter::once(&self.fallback).chain(self.arms.iter().map(|a| &a.result))
    }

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
        let ty = result_type(self.results(), columns)?;
        self.ty = ty;
        Ok(())
    }

    pub(super) fn all_children(&self, check: &impl Fn(&Expr) -> bool) -> bool {
        self.operand.as_ref().is_none_or(check)
            && self
                .arms
                .iter()
                .all(|a| a.tests.iter().all(|(_, x, _)| check(x)) && check(&a.result))
            && check(&self.fallback)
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

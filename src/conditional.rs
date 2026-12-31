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

impl Expr {
    // Bind a copy of the whole constant tree: arithmetic can narrow, and
    // binding the original would erase casts needed by DESCRIBE.
    fn literal_tree(&self) -> Option<Self> {
        let child = |x: &Self| x.literal_tree().map(Box::new);
        Some(match self {
            Self::Literal(v) => Self::Literal(v.clone()),
            Self::Decimal(v, w, s) => Self::Decimal(v.clone(), *w, *s),
            Self::Cast(x, ty) => Self::Cast(child(x)?, *ty),
            Self::Abs(x) => Self::Abs(child(x)?),
            Self::Neg(x) => Self::Neg(child(x)?),
            Self::Not(x) => Self::Not(child(x)?),
            Self::IsNull(x, n) => Self::IsNull(child(x)?, *n),
            Self::IsTruth(x, t, n) => Self::IsTruth(child(x)?, *t, *n),
            Self::Binary(l, op, r) => Self::Binary(child(l)?, op.clone(), child(r)?),
            Self::NullIf(l, r) => Self::NullIf(child(l)?, child(r)?),
            Self::Distinct(l, r, n) => Self::Distinct(child(l)?, child(r)?, *n),
            _ => return None,
        })
    }

    pub(super) fn literal_expression(&self) -> bool {
        self.literal_tree().is_some()
    }

    pub(super) fn literal_value(&self) -> Option<Value> {
        self.literal_tree()?.eval_constant().ok()
    }

    fn known_non_null(&self) -> bool {
        self.literal_value().is_some_and(|v| v != Value::Null)
    }

    pub(super) fn constant_filter(&self) -> Option<bool> {
        let mut test = self.literal_tree()?;
        test.bind(&[], &[]).ok()?;
        test.matches_filter(&[], true).ok()
    }
}

fn constant_condition(operand: Option<&Expr>, op: &Token, test: &Expr) -> Option<bool> {
    match operand {
        None => test.constant_filter(),
        Some(left) => left
            .literal_value()?
            .binary(op, &test.literal_value()?)
            .ok()
            .map(|v| v == Value::Bool(true)),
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
            self.display_word(" WHEN (");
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
            if operand.is_none() {
                self.display_word(") THEN (");
            }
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
            if operand.is_none() {
                self.display_word(") WHEN (");
            }
        }
        let has_else = self.keyword("else");
        let fallback = if has_else {
            if operand.is_none() {
                self.display_word(") ELSE");
            }
            self.branch(depth, done)?
        } else {
            Expr::Literal(Value::Null)
        };
        self.require("end")?;
        if operand.is_none() && !has_else {
            self.display_word(") ELSE NULL END");
        }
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
                        tests: vec![(Token::Eq, first)],
                        result,
                    }],
                    fallback,
                    ty: Type::Null,
                }))
            }
            "nullif" => {
                self.expect(Token::Comma)?;
                Expr::NullIf(Box::new(first), Box::new(self.expr(0, depth)?))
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
    metadata: bool,
) -> Result<Type> {
    let ty = args
        .map(|x| super::InferredType::of(x, columns, metadata))
        .reduce(super::InferredType::combine)
        .unwrap_or(super::InferredType::Typed(Type::Null))
        .resolve();
    if ty == Type::Mixed {
        return Err("incompatible conditional result types".into());
    }
    Ok(ty)
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum BranchRole {
    Comparison,
    Predicate,
    Result,
}

impl Expr {
    pub(super) fn visit_branches<'a>(
        &'a self,
        mut visit: impl FnMut(&'a Expr, BranchRole) -> Option<()>,
    ) -> Option<()> {
        match self {
            Self::Case(case) => {
                let role = if let Some(expr) = &case.operand {
                    visit(expr, BranchRole::Comparison)?;
                    BranchRole::Comparison
                } else {
                    BranchRole::Predicate
                };
                for arm in &case.arms {
                    for (_, test) in &arm.tests {
                        visit(test, role)?;
                    }
                    visit(&arm.result, BranchRole::Result)?;
                }
                visit(&case.fallback, BranchRole::Result)?;
            }
            Self::Coalesce(args, _) => {
                for arg in args {
                    visit(arg, BranchRole::Result)?;
                }
            }
            _ => unreachable!(),
        }
        Some(())
    }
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
        self.ty = self.result_type(columns, false)?;
        Ok(())
    }

    pub(super) fn result_type(&self, columns: &[Type], metadata: bool) -> Result<Type> {
        result_type(self.results(), columns, metadata)
    }

    pub(super) fn all_nodes(&self, check: &impl Fn(&Expr) -> bool) -> bool {
        self.operand.as_ref().is_none_or(|x| x.all_nodes(check))
            && self.arms.iter().all(|a| {
                a.tests.iter().all(|(_, x)| x.all_nodes(check)) && a.result.all_nodes(check)
            })
            && self.fallback.all_nodes(check)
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
                    return arm.result.eval(row)?.cast(self.ty);
                }
            }
        }
        self.fallback.eval(row)?.cast(self.ty)
    }
}

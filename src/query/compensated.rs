use super::{Aggregate, Expr, Parser, Result, Token, Type, Value};

pub(crate) struct Compensated {
    input: Expr,
    output: Expr,
    average: bool,
    groups: Vec<Accumulator>,
}

#[derive(Clone, Default)]
struct Accumulator {
    sum: f64,
    correction: f64,
    count: usize,
}

impl Accumulator {
    fn add(&mut self, value: f64) {
        // FastTwoSum subtracts the larger operand first. Subtracting the smaller
        // one can overflow near f64::MAX even when the sum itself is finite.
        let next = self.sum + value;
        self.correction += if self.sum.abs() >= value.abs() {
            (self.sum - next) + value
        } else {
            (value - next) + self.sum
        };
        self.sum = next;
        self.count += 1;
    }

    fn finish(&self, average: bool) -> Value {
        if self.count == 0 {
            return Value::Null;
        }
        // Overflow and infinite operands invalidate the rounding correction.
        let total = if self.sum.is_finite() {
            self.sum + self.correction
        } else {
            self.sum
        };
        Value::Real(if average {
            total / self.count as f64
        } else {
            total
        })
    }
}

impl Parser {
    pub(super) fn compensated(&mut self) -> Result<Option<Aggregate>> {
        let average = self.function("favg");
        if !average
            && !self.function("fsum")
            && !self.function("sumkahan")
            && !self.function("kahan_sum")
        {
            return Ok(None);
        }
        let input = self.expr(0, 0)?;
        self.expect(Token::RParen)?;
        // A trailing cast or arithmetic expression sees only the finalized DOUBLE.
        let mut output = self.expr_tail(Expr::Slot(0), 0, 0)?;
        output.bind(&[])?;
        Ok(Some(Aggregate::Compensated(Box::new(Compensated {
            input,
            output,
            average,
            groups: Vec::new(),
        }))))
    }
}

impl Compensated {
    pub(super) fn bind(
        &mut self,
        names: &[(Option<String>, String)],
        columns: &[Type],
    ) -> Result<Type> {
        self.input.bind(names)?;
        match self.input.ty(columns) {
            Type::Int | Type::Float | Type::Double | Type::Null => {}
            _ => return Err("expected numeric argument to FSUM or FAVG".into()),
        }
        Ok(self.output.ty(&[Type::Double]))
    }

    pub(super) fn update(&mut self, row: &[Value], group: usize) -> Result<()> {
        let value = self.input.eval(row)?;
        if value != Value::Null {
            let number = value.real()?;
            if self.groups.len() <= group {
                self.groups.resize_with(group + 1, Accumulator::default);
            }
            self.groups[group].add(number);
        }
        Ok(())
    }

    pub(super) fn finish(&self, group: usize) -> Result<Value> {
        let value = self
            .groups
            .get(group)
            .map_or(Value::Null, |state| state.finish(self.average));
        self.output.eval(&[value])
    }
}

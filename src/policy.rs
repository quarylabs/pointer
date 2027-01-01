use super::{Expr, Parser, Result, Session, Token, Value};
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy)]
pub(super) enum Setting {
    Ieee,
    ErrorOnZero,
}

impl Setting {
    pub(super) fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "ieee_floating_point_ops" => Some(Self::Ieee),
            "error_on_division_by_zero" => Some(Self::ErrorOnZero),
            _ => None,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Ieee => "ieee_floating_point_ops",
            Self::ErrorOnZero => "error_on_division_by_zero",
        }
    }
}

// An explicit SQL NULL is visible to current_setting but uses the built-in
// default during binding. RESET instead removes the override.
#[derive(Clone, Copy, Default)]
struct Overrides([Option<Option<bool>>; 2]);

#[derive(Clone, Copy)]
pub(super) struct Policy([Option<bool>; 2]);

pub(super) enum Fault {
    DivisionByZero,
    Range(&'static str),
}

impl From<Fault> for String {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::DivisionByZero => "Division by zero".into(),
            Fault::Range(detail) => format!("Out of Range Error: {detail}"),
        }
    }
}

impl Policy {
    pub(super) fn read(self, key: Setting) -> Value {
        self.0[key as usize].map_or(Value::Null, Value::Bool)
    }

    pub(super) fn ieee(self) -> bool {
        self.0[Setting::Ieee as usize].unwrap_or(true)
    }

    pub(super) fn zero(self) -> std::result::Result<Value, Fault> {
        if self.0[Setting::ErrorOnZero as usize].unwrap_or(true) {
            Err(Fault::DivisionByZero)
        } else {
            Ok(Value::Null)
        }
    }

    pub(super) fn power(self, base: f64, exponent: f64) -> std::result::Result<Value, Fault> {
        if !self.ieee() && base == 0. && exponent < 0. {
            return Err(Fault::Range("zero raised to a negative power is undefined"));
        }
        // Round only once for exact integer denominators. Approximating 10^-5
        // via log/exp can otherwise miss equality with the literal 0.00001.
        if exponent < 0.
            && -exponent == (-exponent as u32) as f64
            && base != 0.
            && base == (base as i64) as f64
            && let Some(n) = (base as i128).checked_pow(-exponent as u32)
            && n as f64 as i128 == n
        {
            return Ok(Value::Real(1. / n as f64));
        }
        // Avoid mapping system libm into every memory-limited worker just for pow.
        Ok(Value::Real(libm::pow(base, exponent)))
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self([Some(true); 2])
    }
}

pub(super) type Slot = Arc<OnceLock<Policy>>;

#[derive(Default)]
pub(super) struct Settings {
    global: Arc<Mutex<Overrides>>,
    local: Overrides,
}

impl Settings {
    pub(super) fn connect(&self) -> Self {
        Self {
            global: self.global.clone(),
            local: Overrides::default(),
        }
    }

    pub(super) fn snapshot(&self) -> Policy {
        let global = self.global.lock().unwrap();
        Policy(std::array::from_fn(|i| {
            self.local.0[i].or(global.0[i]).unwrap_or(Some(true))
        }))
    }
}

fn boolean(mut expr: Expr) -> Result<Option<bool>> {
    Ok(Some(match expr.eval_constant()? {
        Value::Null => return Ok(None),
        Value::Bool(b) => b,
        Value::Text(text) => match text.to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "on" | "1" => true,
            "false" | "f" | "no" | "n" | "off" | "0" => false,
            _ => return Err("expected boolean setting".into()),
        },
        value => value.real()? != 0.,
    }))
}

impl Session {
    pub(super) fn set_policy(
        &mut self,
        key: Setting,
        global: bool,
        value: Option<Expr>,
    ) -> Result<()> {
        let value = value.map(boolean).transpose()?;
        if global {
            self.numeric.global.lock().unwrap().0[key as usize] = value;
        } else {
            self.numeric.local.0[key as usize] = value;
        }
        Ok(())
    }
}

impl Parser {
    pub(super) fn binary(&mut self, left: Expr, op: Token, right: Expr) -> Expr {
        // Keep setting-independent arithmetic foldable for scalar branch pruning.
        let nonzero = |expr: &Expr| {
            expr.literal_expression()
                && expr.eval(&[]).and_then(|v| v.real()).is_ok_and(|n| n != 0.)
        };
        let needs_policy = match op {
            Token::Div | Token::DuckIntDiv | Token::Mod => !nonzero(&right),
            Token::Caret => !nonzero(&left),
            _ => false,
        };
        let policy = needs_policy.then(|| self.lookups.policy_slot());
        Expr::Binary(Box::new(left), op, Box::new(right), policy)
    }

    pub(super) fn numeric_call(&mut self, depth: u8) -> Result<Option<Expr>> {
        let op = if self.function("power") || self.function("pow") {
            Token::Caret
        } else if self.function("mod") {
            Token::Mod
        } else if self.function("divide") {
            Token::DuckIntDiv
        } else {
            return Ok(None);
        };
        let left = self.expr(0, depth + 1)?;
        self.expect(Token::Comma)?;
        let right = self.expr(0, depth + 1)?;
        self.expect(Token::RParen)?;
        Ok(Some(self.binary(left, op, right)))
    }
}

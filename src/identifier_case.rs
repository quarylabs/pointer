use super::{Result, Token, Value};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy)]
enum Mode {
    Preserve,
    Lower,
    Upper,
}

#[derive(Clone)]
pub(super) struct IdentifierCase {
    mode: Mode,
    // Unlike boolean aliases, explicit mode names retain the supplied spelling.
    pub(super) name: String,
}

impl Default for IdentifierCase {
    fn default() -> Self {
        Self {
            mode: Mode::Preserve,
            name: "preserve_case".into(),
        }
    }
}

impl IdentifierCase {
    fn parse(value: Value) -> Result<Self> {
        if matches!(value, Value::Null) {
            return Err("preserve_identifier_case setting cannot be NULL".into());
        }
        let mut name = value.to_string();
        let mode = match name.to_ascii_lowercase().as_str() {
            "true" | "1" | "t" | "y" | "yes" | "on" => return Ok(Self::default()),
            "false" | "0" | "f" | "n" | "no" | "off" => {
                name = "lowercase".into();
                Mode::Lower
            }
            "preserve_case" => Mode::Preserve,
            "lowercase" => Mode::Lower,
            "uppercase" => Mode::Upper,
            _ => {
                return Err(format!(
                    "Unrecognized parameter for option preserve_identifier_case \"{name}\", expected one of: preserve_case, lowercase, uppercase"
                ));
            }
        };
        Ok(Self { mode, name })
    }

    pub(super) fn fold(&self, tokens: &mut [Token]) {
        let fold = match self.mode {
            Mode::Preserve => return,
            Mode::Lower => str::make_ascii_lowercase,
            Mode::Upper => str::make_ascii_uppercase,
        };
        for token in tokens {
            if let Token::Word(word) = token
                && word.quote_style.is_none()
            {
                fold(&mut word.value);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Settings {
    global: Arc<Mutex<IdentifierCase>>,
    local: Option<IdentifierCase>,
}

impl Settings {
    pub(super) fn connect(&self) -> Self {
        Self {
            global: self.global.clone(),
            local: None,
        }
    }

    pub(super) fn current(&self) -> IdentifierCase {
        self.local
            .clone()
            .unwrap_or_else(|| self.global.lock().unwrap().clone())
    }

    pub(super) fn set(&mut self, global: bool, value: Option<Value>) -> Result<()> {
        let setting = value.map(IdentifierCase::parse).transpose()?;
        if global {
            *self.global.lock().unwrap() = setting.unwrap_or_default();
        } else {
            self.local = setting;
        }
        Ok(())
    }
}

use super::{Result, Type, Value};
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex, OnceLock};

// DuckDB RandomEngine uses PCG-XSH-RR with the default pcg32 stream.
pub(super) struct Pcg(u64);

impl Pcg {
    const INCREMENT: u64 = 1442695040888963407;

    pub(super) fn new(seed: u64) -> Self {
        let mut engine = Self(seed.wrapping_add(Self::INCREMENT));
        engine.next();
        engine
    }

    pub(super) fn next(&mut self) -> u32 {
        let old = self.0;
        self.0 = old
            .wrapping_mul(6364136223846793005)
            .wrapping_add(Self::INCREMENT);
        (((old ^ (old >> 18)) >> 27) as u32).rotate_right((old >> 59) as u32)
    }

    pub(super) fn word(&mut self) -> u64 {
        (u64::from(self.next()) << 32) | u64::from(self.next())
    }
}

#[derive(Clone, Default)]
pub(super) struct Connection(Arc<Mutex<Option<Pcg>>>);

impl Connection {
    pub(super) fn sample_seed(&self) -> u64 {
        self.0.lock().unwrap().as_mut().map_or_else(
            || RandomState::new().hash_one(()),
            |rng| u64::from(rng.next()),
        )
    }

    pub(super) fn set(&self, value: Value) -> Result<Value> {
        if let Value::Real(seed) = value.cast(Type::Double)? {
            if !(-1.0..=1.0).contains(&seed) {
                return Err("SETSEED accepts seed values between -1.0 and 1.0, inclusive".into());
            }
            let normalized = ((seed + 1.0) * f64::from(u32::MAX / 2)) as u32;
            *self.0.lock().unwrap() = Some(Pcg::new(normalized.into()));
        }
        Ok(Value::Null)
    }
}

// Allocate one stream per expression before evaluating rows, even if another
// expression in the same projection calls setseed().
pub(super) struct Stream {
    connection: Connection,
    engine: OnceLock<Mutex<Pcg>>,
}

impl Stream {
    pub(super) fn new(connection: Connection) -> Self {
        Self {
            connection,
            engine: OnceLock::new(),
        }
    }

    pub(super) fn initialize(&self) {
        self.engine.get_or_init(|| {
            let seed = self
                .connection
                .0
                .lock()
                .unwrap()
                .as_mut()
                .map_or_else(|| RandomState::new().hash_one(()), Pcg::word);
            Mutex::new(Pcg::new(seed))
        });
    }

    pub(super) fn draw(&self) -> Value {
        let word = self
            .engine
            .get()
            .expect("initialized random")
            .lock()
            .unwrap()
            .word();
        Value::Real(word as f64 / (1_u128 << 64) as f64)
    }
}

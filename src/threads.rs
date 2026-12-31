use super::{Expr, Result, Row, Value};
use std::{sync::Mutex, thread};

#[derive(Clone, Copy)]
pub(super) enum Setting {
    Threads,
    PreserveInsertionOrder,
}

impl Setting {
    pub(super) fn parse(name: &str) -> Result<Self> {
        match name.to_ascii_lowercase().as_str() {
            "threads" | "worker_threads" => Ok(Self::Threads),
            "preserve_insertion_order" => Ok(Self::PreserveInsertionOrder),
            _ => Err(format!("unsupported setting {name}")),
        }
    }
}

pub(super) struct Snapshot {
    pub threads: i32,
    pub preserve_insertion_order: bool,
}

pub(super) fn boolean(value: Expr) -> Result<bool> {
    let value = match value {
        Expr::Column(None, name) => Value::Text(name),
        mut expr => expr.eval_constant()?,
    };
    match value {
        Value::Bool(b) => Ok(b),
        Value::Json(_) => match value.cast(super::Type::Bool)? {
            Value::Bool(b) => Ok(b),
            _ => Err("preserve_insertion_order requires a boolean".into()),
        },
        Value::TinyInt(n) => Ok(n != 0),
        Value::SmallInt(n) => Ok(n != 0),
        Value::Int(n) => Ok(n != 0),
        Value::BigInt(n) => Ok(n != 0),
        Value::HugeInt(n) => Ok(n != 0),
        Value::Float(n) => Ok(n != 0.0),
        Value::Real(n) => Ok(n != 0.0),
        Value::Text(s) => match s.to_ascii_lowercase().as_str() {
            "true" | "t" | "yes" | "y" | "on" | "1" => Ok(true),
            "false" | "f" | "no" | "n" | "off" | "0" => Ok(false),
            _ => Err("expected boolean for preserve_insertion_order".into()),
        },
        Value::Null | Value::TextList(_) => {
            Err("preserve_insertion_order requires a boolean".into())
        }
    }
}

const MAX_THREADS: i32 = 64;
pub(super) const PARALLEL_ROW_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct Threads {
    default: i32,
    state: Mutex<State>,
}

struct State {
    limit: i32,
    preserve_insertion_order: bool,
    helpers: usize,
}

impl Default for Threads {
    fn default() -> Self {
        let default =
            thread::available_parallelism().map_or(1, |n| n.get().min(MAX_THREADS as usize) as i32);
        Self {
            default,
            state: Mutex::new(State {
                limit: default,
                preserve_insertion_order: true,
                helpers: 0,
            }),
        }
    }
}

impl Threads {
    // The connection runs the first partition. Only background workers draw
    // from the database-wide budget; resizing affects subsequent reservations.
    pub(super) fn for_rows(
        &self,
        rows: &mut [Row],
        work: impl Fn(usize, &mut [Row]) -> Result<()> + Sync,
    ) -> Result<()> {
        const GRAIN: usize = 16_384;
        let partitions = rows.len() / GRAIN;
        // Count at least one value per row, not just the Vec headers. Large
        // scans spread across helpers can fragment the allocator's arenas.
        let bytes = rows
            .len()
            .saturating_mul(size_of::<Row>() + size_of::<Value>());
        if partitions < 2 || bytes > PARALLEL_ROW_BYTES {
            return work(0, rows);
        }
        let reservation = {
            let mut state = self.state.lock().unwrap();
            let available = (state.limit as usize - 1).saturating_sub(state.helpers);
            let helpers = available.min(partitions - 1);
            state.helpers += helpers;
            Reservation {
                threads: self,
                helpers,
            }
        };
        if reservation.helpers == 0 {
            return work(0, rows);
        }
        let size = rows.len().div_ceil(reservation.helpers + 1);
        let (first, rest) = rows.split_at_mut(size);
        let work = &work;
        thread::scope(|scope| {
            let mut workers = Vec::new();
            for (index, chunk) in rest.chunks_mut(size).enumerate() {
                let worker = thread::Builder::new()
                    // Keep large reservations within the materializing executor's address budget.
                    .stack_size(1024 * 1024)
                    .spawn_scoped(scope, move || work((index + 1) * size, chunk))
                    .map_err(|e| format!("query worker spawn failed: {e}"))?;
                workers.push(worker);
            }
            let mut result = work(0, first);
            for worker in workers {
                result = result.and(
                    worker
                        .join()
                        .unwrap_or_else(|_| Err("query worker panicked".into())),
                );
            }
            result
        })
    }

    pub(super) fn snapshot(&self, session_order: Option<bool>) -> Snapshot {
        let state = self.state.lock().unwrap();
        Snapshot {
            threads: state.limit,
            preserve_insertion_order: session_order.unwrap_or(state.preserve_insertion_order),
        }
    }

    pub(super) fn set_order(&self, order: Option<bool>) {
        self.state.lock().unwrap().preserve_insertion_order = order.unwrap_or(true);
    }

    pub(super) fn set(&self, value: Option<Expr>) -> Result<()> {
        let n = match value.map(|mut x| x.eval_constant()).transpose()? {
            None => self.default,
            Some(Value::Text(s)) => s
                .trim()
                .parse()
                .map_err(|_| "Invalid Input Error: Failed to cast value to BIGINT")?,
            Some(Value::Null) => {
                return Err("Invalid Input Error: threads must be a positive integer".into());
            }
            Some(value) => value
                .implicit_int()
                .ok_or("expected integer thread count")?,
        };
        if n < 1 {
            return Err("Syntax Error: Must have at least 1 thread!".into());
        }
        if n > MAX_THREADS {
            return Err(format!("thread limit is {MAX_THREADS}"));
        }
        self.state.lock().unwrap().limit = n;
        Ok(())
    }
}

struct Reservation<'a> {
    threads: &'a Threads,
    helpers: usize,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.threads.state.lock().unwrap().helpers -= self.helpers;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;
    use std::collections::HashSet;

    #[test]
    fn large_row_buffers_stay_on_the_calling_thread() {
        let threads = Threads::default();
        threads.set(Some(Expr::Literal(Value::Int(16)))).unwrap();
        let caller = thread::current().id();
        for rows_len in [200_000, 1_000_000] {
            let mut rows = vec![vec![]; rows_len];
            threads
                .for_rows(&mut rows, |offset, chunk| {
                    assert_eq!(thread::current().id(), caller);
                    assert_eq!((offset, chunk.len()), (0, rows_len));
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn sql_controls_actual_workers_and_shares_reservations() {
        let session = Session::default();
        let caller = thread::current().id();
        let threads = session.committed.lock().unwrap().threads.clone();
        for n in [1, 3, 2] {
            session
                .connect()
                .execute_one(&format!("SET threads={n}"))
                .unwrap();
            let ids = Mutex::new(HashSet::new());
            let mut rows = vec![vec![]; 100_000];
            threads
                .for_rows(&mut rows, |offset, chunk| {
                    ids.lock().unwrap().insert(thread::current().id());
                    if offset == 0 {
                        // Simulate a second query while all helpers are reserved.
                        threads.for_rows(chunk, |_, _| {
                            assert_eq!(thread::current().id(), caller);
                            Ok(())
                        })?;
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(ids.into_inner().unwrap().len(), n);
        }
    }
}

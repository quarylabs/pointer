use super::{Expr, Result, Row, Value};
use std::{sync::Mutex, thread};

pub(super) fn check_name(name: &str) -> Result<()> {
    if name.eq_ignore_ascii_case("threads") || name.eq_ignore_ascii_case("worker_threads") {
        Ok(())
    } else {
        Err(format!("unsupported setting {name}"))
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
                let setting = super::collation::Setting::current();
                let worker = thread::Builder::new()
                    // Keep large reservations within the materializing executor's address budget.
                    .stack_size(1024 * 1024)
                    .spawn_scoped(scope, move || {
                        setting.scope(|| work((index + 1) * size, chunk))
                    })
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

    pub(super) fn count(&self) -> i32 {
        self.state.lock().unwrap().limit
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

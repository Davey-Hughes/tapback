//! A scripted preview converter for tests: writes synthetic bytes, fails or panics on demand,
//! and records every conversion request without spawning `sips` or `ssh`.

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, Barrier, Mutex, MutexGuard, PoisonError};

use crate::preview::PreviewConverter;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct State {
    bytes: Vec<u8>,
    fail: Option<String>,
    fail_once: VecDeque<String>,
    panic: Option<String>,
    panic_once: VecDeque<String>,
    panic_once_for: Vec<(String, String)>,
    barrier: Option<Arc<Barrier>>,
    asked: Vec<String>,
    in_flight: usize,
    max_in_flight: usize,
}

impl Default for State {
    fn default() -> Self {
        Self {
            bytes: b"synthetic preview".to_vec(),
            fail: None,
            fail_once: VecDeque::new(),
            panic: None,
            panic_once: VecDeque::new(),
            panic_once_for: Vec::new(),
            barrier: None,
            asked: Vec::new(),
            in_flight: 0,
            max_in_flight: 0,
        }
    }
}

struct InFlightGuard<'a>(&'a Mutex<State>);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        lock(self.0).in_flight -= 1;
    }
}

/// A configurable stand-in for [`PreviewConverter`]. Clones share the same configuration, call
/// history, and concurrency counters.
#[derive(Clone, Default)]
pub struct FakeConverter {
    state: Arc<Mutex<State>>,
}

impl FakeConverter {
    /// Creates a converter that succeeds with non-empty synthetic bytes.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn edit(self, f: impl FnOnce(&mut State)) -> Self {
        f(&mut lock(&self.state));
        self
    }

    /// Sets the synthetic bytes written to each `part` file.
    #[must_use]
    pub fn bytes(self, bytes: impl Into<Vec<u8>>) -> Self {
        self.edit(|s| s.bytes = bytes.into())
    }

    /// Causes every conversion to fail with `message`.
    #[must_use]
    pub fn fail(self, message: impl Into<String>) -> Self {
        self.edit(|s| s.fail = Some(message.into()))
    }

    /// Enqueues a one-shot failure for the next conversion.
    #[must_use]
    pub fn fail_once(self, message: impl Into<String>) -> Self {
        self.edit(|s| s.fail_once.push_back(message.into()))
    }

    /// Causes every conversion to panic with `message`.
    #[must_use]
    pub fn panic(self, message: impl Into<String>) -> Self {
        self.edit(|s| s.panic = Some(message.into()))
    }

    /// Enqueues a one-shot panic for the next conversion.
    #[must_use]
    pub fn panic_once(self, message: impl Into<String>) -> Self {
        self.edit(|s| s.panic_once.push_back(message.into()))
    }

    /// Enqueues a one-shot panic for the next conversion whose `source` equals `source`.
    #[must_use]
    pub fn panic_once_for(self, source: impl Into<String>, message: impl Into<String>) -> Self {
        self.edit(|s| s.panic_once_for.push((source.into(), message.into())))
    }

    /// Waits on `barrier` during each conversion before failing, panicking, or writing bytes.
    #[must_use]
    pub fn barrier(self, barrier: Arc<Barrier>) -> Self {
        self.edit(|s| s.barrier = Some(barrier))
    }

    /// Removes any configured barrier.
    pub fn clear_barrier(&self) {
        lock(&self.state).barrier = None;
    }

    /// Number of conversion attempts seen so far.
    #[must_use]
    pub fn calls(&self) -> usize {
        lock(&self.state).asked.len()
    }

    /// Every `source` path passed to [`PreviewConverter::convert`], oldest first.
    #[must_use]
    pub fn asked(&self) -> Vec<String> {
        lock(&self.state).asked.clone()
    }

    /// Peak number of conversions running concurrently.
    #[must_use]
    pub fn max_in_flight(&self) -> usize {
        lock(&self.state).max_in_flight
    }
}

impl PreviewConverter for FakeConverter {
    fn convert(&self, source: &str, part: &Path) -> io::Result<()> {
        let (bytes, fail, panic_msg, barrier) = {
            let mut state = lock(&self.state);
            state.asked.push(source.to_owned());
            state.in_flight += 1;
            state.max_in_flight = state.max_in_flight.max(state.in_flight);
            let panic_for = state
                .panic_once_for
                .iter()
                .position(|(target, _)| target == source)
                .map(|pos| state.panic_once_for.remove(pos).1);
            let panic_msg = panic_for
                .or_else(|| state.panic_once.pop_front())
                .or_else(|| state.panic.clone());
            let fail = if panic_msg.is_some() {
                None
            } else {
                state.fail_once.pop_front().or_else(|| state.fail.clone())
            };
            (state.bytes.clone(), fail, panic_msg, state.barrier.clone())
        };
        let _guard = InFlightGuard(&self.state);
        if let Some(barrier) = barrier {
            barrier.wait();
        }
        if let Some(message) = panic_msg {
            panic!("{message}");
        }
        if let Some(message) = fail {
            return Err(io::Error::other(message));
        }
        fs::write(part, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{self, AssertUnwindSafe};

    use super::*;

    #[test]
    fn fake_converter_records_calls_failures_and_panics() {
        let dir = tempfile::tempdir().unwrap();
        let barrier = Arc::new(Barrier::new(1));
        let converter = FakeConverter::new()
            .bytes(b"custom jpeg".to_vec())
            .fail_once("one-shot failure")
            .panic_once("one-shot panic")
            .panic_once_for("/targeted.heic", "targeted panic")
            .barrier(barrier);

        let panicked = panic::catch_unwind(AssertUnwindSafe(|| {
            converter.convert("/a.heic", &dir.path().join("a.part"))
        }));
        assert!(panicked.is_err());

        converter.clear_barrier();
        let targeted = panic::catch_unwind(AssertUnwindSafe(|| {
            converter.convert("/targeted.heic", &dir.path().join("t.part"))
        }));
        assert!(targeted.is_err());

        let err = converter
            .convert("/b.heic", &dir.path().join("b.part"))
            .unwrap_err();
        assert_eq!(err.to_string(), "one-shot failure");

        let ok_part = dir.path().join("c.part");
        converter.convert("/c.heic", &ok_part).unwrap();
        assert_eq!(fs::read(&ok_part).unwrap(), b"custom jpeg");
        assert_eq!(converter.calls(), 4);
        assert_eq!(
            converter.asked(),
            ["/a.heic", "/targeted.heic", "/b.heic", "/c.heic"]
        );
        assert_eq!(converter.max_in_flight(), 1);

        let always_panic = FakeConverter::new().panic("always panics");
        assert!(
            panic::catch_unwind(AssertUnwindSafe(|| {
                always_panic.convert("/d.heic", &dir.path().join("d.part"))
            }))
            .is_err()
        );
    }
}

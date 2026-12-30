//! The end of the process's log, between two lines (#1538).
//!
//! A process can exit while another of its threads writes a log line. Linux
//! can then stop that `write` part of the way, so the log ends in a cut line.
//! Each line for a sink of the global subscriber therefore passes a [`Gate`],
//! and [`finish`](super::finish) closes it.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Counts the lines that are being written, and refuses new ones once closed.
///
/// The mutex is held only to change the state, never during a write. So one
/// sink that blocks holds up neither the lines of another nor [`Self::close`]
/// beyond its limit.
#[derive(Debug)]
pub(super) struct Gate {
    state: Mutex<State>,
    /// Signalled when the last line that a closed gate waits for ends.
    idle: Condvar,
}

#[derive(Debug)]
struct State {
    writing: usize,
    closed: bool,
}

impl Gate {
    pub(super) const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                writing: 0,
                closed: false,
            }),
            idle: Condvar::new(),
        }
    }

    /// Starts a line, which ends when the result is dropped, also by a panic.
    /// `None` means that the gate is closed and the line must not be written.
    pub(super) fn enter(&self) -> Option<Line<'_>> {
        let mut state = self.state();
        if state.closed {
            return None;
        }
        state.writing += 1;
        Some(Line(self))
    }

    /// Refuses every new line from now on, and waits at most `limit` for those
    /// in progress. Returns whether all of them ended.
    pub(super) fn close(&self, limit: Duration) -> bool {
        let mut state = self.state();
        state.closed = true;
        let (state, _) = self
            .idle
            .wait_timeout_while(state, limit, |state| state.writing > 0)
            .unwrap_or_else(PoisonError::into_inner);
        state.writing == 0
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A line in progress.
#[derive(Debug)]
pub(super) struct Line<'a>(&'a Gate);

impl Drop for Line<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.writing -= 1;
        if state.closed && state.writing == 0 {
            self.0.idle.notify_all();
        }
    }
}

#[cfg(test)]
mod tests;

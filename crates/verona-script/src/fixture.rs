//! In-memory runtime for host integration tests (#181).
//!
//! Its source is a JSON array of tool names. Each call receives
//! `{"input":"..."}`, initially an empty string. A successful text reply is
//! passed to the next call or returned from the script. There is one script
//! frame. The fixture charges the program strings, call slots and input bytes
//! against its memory limit. It never dispatches a tool or performs I/O.
//!
//! It charges the time each step takes against the execution-time limit by
//! tokio's clock. The script tool runs each step on tokio's blocking pool
//! (`crates/verona-script/src/tools.rs`), so a host test that pauses time
//! sees the fixture spend none.

use crate::{
    HostCall, HostReply, Limits, Resource, Runtime, RuntimeError, Snapshot, Step, Suspension,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;

const ID: &str = "verona-test-pipeline";
const VERSION: &str = "1";

/// A deterministic backend for exercising a host without an interpreter dependency.
#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryRuntime;

#[derive(Serialize, Deserialize)]
struct State {
    calls: Vec<String>,
    index: usize,
    arguments: Value,
    limits: Limits,
    elapsed: Duration,
}

impl Runtime for MemoryRuntime {
    #[expect(
        clippy::disallowed_methods,
        reason = "#762 decides: the time the fixture charges against its limit"
    )]
    fn start(&self, source: &str, limits: Limits) -> Result<Step, RuntimeError> {
        let started = Instant::now();
        if source.len() > limits.memory_bytes {
            return Err(RuntimeError::Limit(Resource::Memory));
        }
        let calls: Vec<String> =
            serde_json::from_str(source).map_err(|err| RuntimeError::Script(err.to_string()))?;
        if calls.iter().any(String::is_empty) {
            return Err(RuntimeError::Script("tool name must not be empty".into()));
        }
        let state = State {
            calls,
            index: 0,
            arguments: json!({"input":""}),
            limits,
            elapsed: Duration::ZERO,
        };
        state.advance(started)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "#762 decides: the time the fixture charges against its limit"
    )]
    fn restore(
        &self,
        snapshot: &Snapshot,
        ceiling: Limits,
    ) -> Result<Box<dyn Suspension>, RuntimeError> {
        if snapshot.runtime != ID || snapshot.version != VERSION {
            return Err(RuntimeError::IncompatibleSnapshot);
        }
        let started = Instant::now();
        // Account for both metadata and JSON string escaping before decoding.
        if snapshot.bytes.len() > ceiling.memory_bytes.saturating_mul(6).saturating_add(512) {
            return Err(RuntimeError::Limit(Resource::Memory));
        }
        let mut state: State =
            serde_json::from_slice(&snapshot.bytes).map_err(|_| RuntimeError::InvalidSnapshot)?;
        if state.index >= state.calls.len()
            || state.calls.iter().any(String::is_empty)
            || !state.arguments.as_object().is_some_and(|args| {
                args.len() == 1 && args.get("input").is_some_and(Value::is_string)
            })
        {
            return Err(RuntimeError::InvalidSnapshot);
        }
        state.limits = state.limits.limited_by(ceiling);
        state.check(started)?;
        Ok(Box::new(state))
    }
}

impl State {
    fn check(&mut self, started: Instant) -> Result<(), RuntimeError> {
        if self.limits.recursion_depth == 0 {
            return Err(RuntimeError::Limit(Resource::Recursion));
        }
        if self.index < self.calls.len() && self.index >= self.limits.host_calls {
            return Err(RuntimeError::Limit(Resource::HostCalls));
        }
        let memory = self
            .calls
            .iter()
            .fold(
                self.calls.capacity().saturating_mul(size_of::<String>()),
                |n, name| n.saturating_add(name.capacity()),
            )
            .saturating_add(match &self.arguments["input"] {
                Value::String(text) => text.capacity(),
                _ => 0,
            });
        if memory > self.limits.memory_bytes {
            return Err(RuntimeError::Limit(Resource::Memory));
        }
        self.elapsed = self.elapsed.saturating_add(started.elapsed());
        if self.elapsed >= self.limits.execution_time {
            return Err(RuntimeError::Limit(Resource::Time));
        }
        Ok(())
    }

    fn advance(mut self, started: Instant) -> Result<Step, RuntimeError> {
        self.check(started)?;
        if self.index == self.calls.len() {
            return Ok(Step::Complete(self.arguments["input"].take()));
        }
        Ok(Step::Suspended(Box::new(self)))
    }
}

impl Suspension for State {
    fn call(&self) -> HostCall<'_> {
        HostCall {
            name: &self.calls[self.index],
            arguments: &self.arguments,
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "#762 decides: the time the fixture charges against its limit"
    )]
    fn resume(mut self: Box<Self>, reply: HostReply) -> Result<Step, RuntimeError> {
        let started = Instant::now();
        let text = match reply {
            HostReply::Value(Value::String(text)) => text,
            HostReply::Value(_) => {
                return Err(RuntimeError::Script("fixture expects a text reply".into()));
            }
            HostReply::Error(error) => return Err(RuntimeError::Script(error)),
        };
        self.index += 1;
        self.arguments["input"] = Value::String(text);
        self.advance(started)
    }

    fn snapshot(&self) -> Result<Option<Snapshot>, RuntimeError> {
        Ok(Some(Snapshot {
            runtime: ID.into(),
            version: VERSION.into(),
            bytes: serde_json::to_vec(self).map_err(|_| RuntimeError::InvalidSnapshot)?,
        }))
    }
}

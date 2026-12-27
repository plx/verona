//! Script execution that suspends at each host tool call (#181).
//!
//! A runtime only describes the requested call. The engine owns tool lookup,
//! authorization, journal records and dispatch. Consuming the suspended
//! execution resumes it exactly once with the outcome of that operation.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod fixture;
#[cfg(feature = "monty")]
pub mod monty;
pub mod stubs;
pub mod tools;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use thiserror::Error;
use verona_types::ToolName;

/// Upper bounds on one execution, including execution continued from a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Maximum interpreter-owned memory in bytes.
    pub memory_bytes: usize,
    /// Time executing script code. Time suspended in the host is excluded.
    pub execution_time: Duration,
    /// Maximum number of simultaneously active script frames.
    pub recursion_depth: usize,
    /// Maximum number of host calls the execution may issue in total.
    pub host_calls: usize,
}

impl Limits {
    /// Apply a caller's current ceiling without expanding the saved allowance.
    #[must_use]
    pub fn limited_by(self, ceiling: Self) -> Self {
        Self {
            memory_bytes: self.memory_bytes.min(ceiling.memory_bytes),
            execution_time: self.execution_time.min(ceiling.execution_time),
            recursion_depth: self.recursion_depth.min(ceiling.recursion_depth),
            host_calls: self.host_calls.min(ceiling.host_calls),
        }
    }
}

/// Versioned, opaque representation of one paused interpreter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Backend identity.
    pub runtime: String,
    /// Backend's snapshot compatibility version.
    pub version: String,
    /// Backend-owned bytes needed to recover the pending host call.
    pub bytes: Vec<u8>,
}

/// An operation the host must resolve before the script can proceed.
#[derive(Debug, Clone, Copy)]
pub struct HostCall<'a> {
    /// The qualified tool name requested by the script.
    pub name: &'a ToolName,
    /// Its JSON arguments, interpreted by the host's tool registry.
    pub arguments: &'a Value,
}

/// The host's response to a suspended call, including a denial or tool error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostReply {
    /// Script-visible value returned by the tool.
    Value(Value),
    /// Script-visible failure returned by the host.
    Error(String),
}

/// Successful progress of an interpreter after starting or resuming.
pub enum Step {
    /// Execution returned its final value.
    Complete(Value),
    /// The script yielded before invoking a host tool.
    Suspended(Box<dyn Suspension>),
}

impl std::fmt::Debug for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Complete(value) => f.debug_tuple("Complete").field(value).finish(),
            Self::Suspended(suspension) => f
                .debug_tuple("Suspended")
                .field(&suspension.call().name)
                .finish(),
        }
    }
}

/// Ownership of a live interpreter while one or more host calls are outstanding.
pub trait Suspension: Send {
    /// Inspect the first pending request. Repeated inspection has no external effect.
    fn call(&self) -> HostCall<'_>;
    /// Inspect all calls ready together. The host may execute permitted
    /// calls concurrently, then submit their results in this order using
    /// [`Self::resume`]. Inspecting a call never dispatches it.
    fn calls(&self) -> Vec<HostCall<'_>> {
        vec![self.call()]
    }
    /// Resume with the result of the first pending call.
    ///
    /// # Errors
    /// Returns a script or resource failure if execution cannot continue.
    fn resume(self: Box<Self>, reply: HostReply) -> Result<Step, RuntimeError>;
    /// Serialize this suspension, including outstanding call and consumed limits.
    ///
    /// # Errors
    /// Returns an error if a supported backend cannot encode a snapshot.
    fn snapshot(&self) -> Result<Option<Snapshot>, RuntimeError> {
        Ok(None)
    }
}

/// A script backend. Implementations must interrupt computation at the supplied
/// limits and yield before every host call, even when the tool name is unknown.
pub trait Runtime: Send + Sync {
    /// Bind the same immutable tool selection that the host advertises for
    /// this script. Untyped backends leave validation entirely to the host.
    #[must_use]
    fn bind_stubs(self, _stubs: std::sync::Arc<stubs::ToolStubs>) -> Self
    where
        Self: Sized,
    {
        self
    }

    /// Start source in this backend's language.
    ///
    /// # Errors
    /// Reports invalid source, runtime failure or exhausted limits.
    fn start(&self, source: &str, limits: Limits) -> Result<Step, RuntimeError>;
    /// Restore to the same pending call. The host decides whether an operation
    /// already has a recorded result before dispatching or resuming.
    ///
    /// # Errors
    /// Reports unsupported snapshots, an incompatible version, malformed state
    /// or a ceiling already exceeded by the saved execution.
    fn restore(
        &self,
        _snapshot: &Snapshot,
        _ceiling: Limits,
    ) -> Result<Box<dyn Suspension>, RuntimeError> {
        Err(RuntimeError::SnapshotsUnavailable)
    }
}

/// A resource limit that stopped the script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    /// Interpreter-owned state exceeded its memory allowance.
    Memory,
    /// The cumulative execution deadline expired.
    Time,
    /// The script reached its recursion bound.
    Recursion,
    /// Another host call would exceed the cumulative quota.
    HostCalls,
}

/// Failures shared by interpreter backends.
#[derive(Debug, Error)]
pub enum RuntimeError {
    /// Source did not parse or script evaluation raised an error.
    #[error("script failed: {0}")]
    Script(String),
    /// A configured resource ceiling was exceeded.
    #[error("script exceeded its {0:?} limit")]
    Limit(Resource),
    /// This backend does not snapshot suspended executions.
    #[error("this script runtime does not support snapshots")]
    SnapshotsUnavailable,
    /// The backend cannot read this runtime or version tag.
    #[error("incompatible script runtime or snapshot version")]
    IncompatibleSnapshot,
    /// Bytes do not describe a valid suspended state.
    #[error("invalid script snapshot")]
    InvalidSnapshot,
}

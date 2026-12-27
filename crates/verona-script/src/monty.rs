//! A process-isolated Monty interpreter for the script protocol (#210).
//!
//! Each run uses a host-selected Monty worker with no filesystem mounts.
//! Use `await tool(field=value)` or `await asyncio.gather(...)` to request
//! host calls. Decisions about which calls may execute belong to the host.
//! A suspension contains the stopped worker's authenticated dump. Resuming
//! it requires no surviving process or interpreter state.

mod snapshot;
#[cfg(test)]
mod tests;
mod values;
mod worker;

use std::{
    collections::VecDeque,
    fmt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use monty_types::MONTY_VERSION;
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use snapshot::SnapshotKey;
use verona_process::RunError;
use verona_types::ToolName;

use crate::{
    HostCall, HostReply, Limits, Resource, Runtime, RuntimeError, Snapshot, Step, Suspension,
    stubs::ToolStubs,
};

type Result<T> = std::result::Result<T, RuntimeError>;

/// How long [`MontyRuntime::new`] waits for the worker to print its version.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Host binding for the official Monty worker. No worker is started at
/// application startup or while a script waits for host replies.
#[derive(Clone)]
pub struct MontyRuntime {
    executable: PathBuf,
    key: SnapshotKey,
    stubs: Option<Arc<ToolStubs>>,
}

// SnapshotKey has its own redaction. Keep the registered tool definitions
// out of the runtime's Debug output too.
impl fmt::Debug for MontyRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MontyRuntime")
            .field("executable", &self.executable)
            .finish_non_exhaustive()
    }
}

impl MontyRuntime {
    /// Check a trusted absolute worker path against the pinned version.
    /// The host must protect this executable and supply a private, random
    /// 32-byte key dedicated to its snapshots. Restoring in a new process
    /// requires the same key. The MAC authenticates bytes but does not hide
    /// their contents, grant permission or detect repeated restoration.
    ///
    /// The check runs the worker with `--version` and an empty environment,
    /// in a process tree of its own. A worker that has not exited after 10
    /// seconds is killed, together with anything it started, and the check
    /// fails.
    ///
    /// # Errors
    /// Returns a script configuration error for a missing, relative,
    /// incompatible or unresponsive worker.
    pub fn new(executable: impl AsRef<Path>, key: SnapshotKey) -> Result<Self> {
        let path = executable.as_ref();
        if !path.is_absolute() {
            return Err(RuntimeError::Script(
                "provide an absolute Monty worker path".into(),
            ));
        }
        check_version(path, VERSION_PROBE_TIMEOUT)?;
        Ok(Self {
            executable: path.to_owned(),
            key,
            stubs: None,
        })
    }

    /// Check scripts against these host-selected tools before execution.
    /// Suspended calls carry their qualified tool name. The host must
    /// still check permission and dispatch through the ordinary tool path.
    /// Restoring a typed snapshot requires the same tool definitions.
    #[must_use]
    pub fn with_stubs(mut self, stubs: ToolStubs) -> Self {
        self.stubs = Some(Arc::new(stubs));
        self
    }
}

/// Check that the worker at `path` reports the pinned version within
/// `timeout`.
#[expect(
    clippy::disallowed_methods,
    reason = "builds the probe's command for verona_process::run, which kills its process tree and enforces the timeout"
)]
fn check_version(path: &Path, timeout: Duration) -> Result<()> {
    let mut command = Command::new(path);
    command
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let version = verona_process::run(command, Some(timeout)).map_err(probe_error)?;
    let expected = format!("monty-runtime {MONTY_VERSION}");
    if !version.status.success() || String::from_utf8_lossy(&version.stdout).trim() != expected {
        return Err(RuntimeError::Script(format!("install {expected}")));
    }
    Ok(())
}

/// Why the version check got no answer. Only a worker that did not start
/// points at its program or path.
fn probe_error(error: RunError) -> RuntimeError {
    RuntimeError::Script(match error {
        RunError::Spawn(e) => format!("cannot start Monty worker: {e}"),
        RunError::Io(e) => format!("Monty worker started, but its version check failed: {e}"),
        RunError::TimedOut { timeout, .. } => {
            format!("Monty worker did not report its version within {timeout:?}")
        }
    })
}

impl Runtime for MontyRuntime {
    fn bind_stubs(mut self, stubs: Arc<ToolStubs>) -> Self {
        self.stubs = Some(stubs);
        self
    }

    fn start(&self, source: &str, limits: Limits) -> Result<Step> {
        let state = State {
            limits,
            issued: 0,
            retained: 0,
            pending: VecDeque::new(),
            answers: Vec::new(),
        };
        state.check(source.len())?;
        worker::run(self, state, worker::Input::Source(source))
    }

    fn restore(&self, snapshot: &Snapshot, ceiling: Limits) -> Result<Box<dyn Suspension>> {
        let mut paused = snapshot::open(self, snapshot)?;
        if paused.tighten(ceiling)? {
            paused.dump = worker::check_time(self, &paused.state, paused.dump)?;
        }
        Ok(Box::new(paused))
    }
}

#[derive(Serialize, Deserialize)]
struct Call {
    id: u32,
    name: ToolName,
    arguments: Value,
}

impl Call {
    fn view(&self) -> HostCall<'_> {
        HostCall {
            name: &self.name,
            arguments: &self.arguments,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct State {
    limits: Limits,
    issued: usize,
    // Bounded host-side representations of calls and partial replies.
    retained: usize,
    pending: VecDeque<Call>,
    answers: Vec<(u32, HostReply)>,
}

impl State {
    fn check(&self, bytes: usize) -> Result<()> {
        if self.issued > self.limits.host_calls {
            return Err(RuntimeError::Limit(Resource::HostCalls));
        }
        if self.limits.memory_bytes == 0 || bytes.max(self.retained) > self.limits.memory_bytes {
            return Err(RuntimeError::Limit(Resource::Memory));
        }
        if self.limits.execution_time.as_micros() == 0 {
            return Err(RuntimeError::Limit(Resource::Time));
        }
        if self.limits.recursion_depth == 0 {
            return Err(RuntimeError::Limit(Resource::Recursion));
        }
        Ok(())
    }
}

struct Paused {
    runtime: MontyRuntime,
    state: State,
    dump: Vec<u8>,
}

impl Paused {
    // Check host-visible limits first. Only a stricter time budget needs
    // the interpreter's execution clock from inside the authenticated dump.
    fn tighten(&mut self, ceiling: Limits) -> Result<bool> {
        let saved = self.state.limits;
        self.state.limits = saved.limited_by(ceiling);
        self.state.check(self.dump.len())?;
        Ok(ceiling.execution_time < saved.execution_time)
    }
}

impl Suspension for Paused {
    fn call(&self) -> HostCall<'_> {
        self.state.pending[0].view()
    }

    fn calls(&self) -> Vec<HostCall<'_>> {
        self.state.pending.iter().map(Call::view).collect()
    }

    fn resume(mut self: Box<Self>, reply: HostReply) -> Result<Step> {
        let call = self
            .state
            .pending
            .pop_front()
            .ok_or(RuntimeError::InvalidSnapshot)?;
        // A batch may remain suspended for a long time. Reject oversized
        // or non-JSON replies before retaining or snapshotting any of them.
        if !self.state.pending.is_empty() {
            let mut remaining =
                values::Budget(self.state.limits.memory_bytes - self.state.retained);
            remaining.reply(&reply)?;
            self.state.retained = self.state.limits.memory_bytes - remaining.0;
        }
        self.state.answers.push((call.id, reply));
        if !self.state.pending.is_empty() {
            return Ok(Step::Suspended(self));
        }
        worker::run(&self.runtime, self.state, worker::Input::Dump(self.dump))
    }

    fn snapshot(&self) -> Result<Option<Snapshot>> {
        snapshot::seal(self).map(Some)
    }
}

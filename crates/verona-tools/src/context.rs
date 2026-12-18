//! The context a tool call runs in.
//!
//! Owned by #61: Tool trait, registry, metadata, and result model.
//!
//! A [`ToolContext`] carries the [`OperationId`] of the call, a
//! [`CancellationToken`](tokio_util::sync::CancellationToken), a
//! [`ProgressSink`] for live updates (#226), and an optional
//! [`EnvironmentHandle`].
//!
//! The execution environment trait lives in `verona-exec`, which depends on
//! this crate, so the handle is type-erased here. A tool that needs the
//! environment asks for the type it expects with
//! [`ToolContext::environment_as`].

use std::any::Any;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use verona_model::id::{IdGen, OperationId, SequentialIdGen};

use crate::result::ToolError;

mod progress;
pub use progress::ToolTimeouts;

/// The old path of a tool call's cancellation token.
///
/// Tool calls and provider streams share one token type,
/// [`tokio_util::sync::CancellationToken`]. Name it there.
#[deprecated(note = "name tokio_util::sync::CancellationToken directly, #831")]
pub type CancellationToken = tokio_util::sync::CancellationToken;

/// The old path of the future that waits for a token and owns it.
///
/// [`tokio_util::sync::CancellationToken::cancelled_owned`] returns this
/// type. Its `cancelled` borrows the token instead.
#[deprecated(note = "name tokio_util::sync::WaitForCancellationFutureOwned directly, #831")]
pub type Cancelled = tokio_util::sync::WaitForCancellationFutureOwned;

/// The session's read policy for individual entries discovered by a tool
/// that walks a directory. A directory refused here is pruned from the walk.
pub trait ReadPathFilter: fmt::Debug + Send + Sync {
    /// Whether the tool may visit this path.
    fn allows(&self, path: &Path) -> bool;
}

/// A progress update from a running tool.
///
/// The fields follow MCP progress notifications: an amount done so far, an
/// optional total, and an optional message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
// Forces construction through `Progress::new` outside this crate.
#[non_exhaustive]
pub struct Progress {
    /// How much is done. It should increase with each update.
    pub progress: f64,
    /// The total amount, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    /// A short human-readable message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Progress {
    /// An update with the amount done so far.
    #[must_use]
    pub const fn new(progress: f64) -> Self {
        Self {
            progress,
            total: None,
            message: None,
        }
    }

    /// Sets the total.
    #[must_use]
    pub const fn with_total(mut self, total: f64) -> Self {
        self.total = Some(total);
        self
    }

    /// Sets the message.
    #[must_use]
    pub fn with_message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }
}

/// Where a tool's progress updates go.
pub trait ProgressSink: Send + Sync {
    /// Receives one update. It must not block.
    fn report(&self, progress: Progress);
}

/// A [`ProgressSink`] that drops every update.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopProgress;

impl ProgressSink for NoopProgress {
    fn report(&self, _progress: Progress) {}
}

/// A type-erased, cloneable handle to the execution environment.
///
/// The engine wraps whatever environment type it uses, typically
/// `Arc<dyn verona_exec::Environment>`, and a tool asks for that type back.
///
/// ```
/// use std::sync::Arc;
/// use verona_tools::context::EnvironmentHandle;
///
/// #[derive(Debug)]
/// struct Workspace {
///     root: String,
/// }
///
/// let handle = EnvironmentHandle::new(Arc::new(Workspace { root: "/work".into() }));
/// let env = handle.downcast_ref::<Arc<Workspace>>().expect("same type");
/// assert_eq!(env.root, "/work");
/// assert!(handle.downcast_ref::<String>().is_none());
/// ```
#[derive(Clone)]
pub struct EnvironmentHandle {
    value: Arc<dyn Any + Send + Sync>,
    type_name: &'static str,
}

impl EnvironmentHandle {
    /// Wraps an environment value.
    #[must_use]
    pub fn new<T: Any + Send + Sync>(environment: T) -> Self {
        Self {
            value: Arc::new(environment),
            type_name: std::any::type_name::<T>(),
        }
    }

    /// The wrapped value, if it has type `T`.
    #[must_use]
    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.value.downcast_ref::<T>()
    }

    /// Whether the wrapped value has type `T`.
    #[must_use]
    pub fn is<T: Any>(&self) -> bool {
        self.value.is::<T>()
    }

    /// The name of the wrapped type, for diagnostics.
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        self.type_name
    }
}

impl fmt::Debug for EnvironmentHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvironmentHandle")
            .field("type_name", &self.type_name)
            .finish_non_exhaustive()
    }
}

/// The context of one tool call.
///
/// ```
/// use tokio_util::sync::CancellationToken;
/// use verona_tools::context::{ToolContext, test_operation_id};
///
/// let token = CancellationToken::new();
/// let operation = test_operation_id(1);
/// let ctx = ToolContext::new(operation).with_cancellation(token.clone());
/// assert_eq!(ctx.operation_id(), operation);
/// assert!(ctx.check_cancelled().is_ok());
/// token.cancel();
/// assert!(ctx.check_cancelled().is_err());
/// ```
#[derive(Clone)]
pub struct ToolContext {
    operation_id: OperationId,
    traceparent: Option<String>,
    cancellation: tokio_util::sync::CancellationToken,
    progress: Arc<dyn ProgressSink>,
    environment: Option<EnvironmentHandle>,
    read_filter: Option<Arc<dyn ReadPathFilter>>,
}

impl ToolContext {
    /// A context for the operation with this id, with a fresh cancellation
    /// token, no-op progress, and no environment.
    #[must_use]
    pub fn new(operation_id: OperationId) -> Self {
        Self {
            operation_id,
            traceparent: None,
            cancellation: tokio_util::sync::CancellationToken::new(),
            progress: Arc::new(NoopProgress),
            environment: None,
            read_filter: None,
        }
    }

    /// Applies the session's path policy to entries discovered during a walk.
    #[must_use]
    pub fn with_read_filter(mut self, filter: Arc<dyn ReadPathFilter>) -> Self {
        self.read_filter = Some(filter);
        self
    }

    /// Attach the host's W3C trace parent for this operation.
    #[must_use]
    pub fn with_traceparent(mut self, value: String) -> Self {
        self.traceparent = Some(value);
        self
    }

    /// This operation's trace parent, only when the host opts into propagation.
    #[must_use]
    pub fn traceparent(&self) -> Option<&str> {
        self.traceparent.as_deref()
    }

    /// The path filter for a directory walk, if the caller supplied one.
    #[must_use]
    pub fn read_filter(&self) -> Option<Arc<dyn ReadPathFilter>> {
        self.read_filter.clone()
    }

    /// Uses this cancellation token.
    #[must_use]
    pub fn with_cancellation(mut self, token: tokio_util::sync::CancellationToken) -> Self {
        self.cancellation = token;
        self
    }

    /// Sends progress to this sink.
    #[must_use]
    pub fn with_progress(mut self, sink: Arc<dyn ProgressSink>) -> Self {
        self.progress = sink;
        self
    }

    /// Gives the call this execution environment.
    #[must_use]
    pub fn with_environment(mut self, environment: EnvironmentHandle) -> Self {
        self.environment = Some(environment);
        self
    }

    /// The id of the operation this call belongs to, as the engine assigned
    /// it.
    #[must_use]
    pub const fn operation_id(&self) -> OperationId {
        self.operation_id
    }

    /// The call's cancellation token.
    #[must_use]
    pub const fn cancellation(&self) -> &tokio_util::sync::CancellationToken {
        &self.cancellation
    }

    /// Whether the call has been cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }

    /// Returns [`ToolError::Cancelled`] if the call has been cancelled, so a
    /// tool can write `ctx.check_cancelled()?` between steps.
    ///
    /// # Errors
    ///
    /// [`ToolError::Cancelled`] once the token is cancelled.
    pub fn check_cancelled(&self) -> Result<(), ToolError> {
        if self.is_cancelled() {
            Err(ToolError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Reports progress until cancellation. During a registry call, only
    /// finite, increasing progress is delivered, even across context clones.
    pub fn report_progress(&self, progress: Progress) {
        if !self.is_cancelled() {
            self.progress.report(progress);
        }
    }

    /// The execution environment, if the call has one.
    #[must_use]
    pub const fn environment(&self) -> Option<&EnvironmentHandle> {
        self.environment.as_ref()
    }

    /// The execution environment as type `T`.
    ///
    /// # Errors
    ///
    /// [`ToolError::Failed`] if the call has no environment or it is not a
    /// `T`. Either is a wiring mistake in the harness, not the model's fault.
    pub fn environment_as<T: Any>(&self) -> Result<&T, ToolError> {
        let handle = self.environment.as_ref().ok_or_else(|| {
            ToolError::failed("This tool needs an execution environment, and none is available.")
        })?;
        handle.downcast_ref::<T>().ok_or_else(|| {
            ToolError::failed(format!(
                "This tool needs an execution environment of type `{}`, but the harness provided `{}`.",
                std::any::type_name::<T>(),
                handle.type_name()
            ))
        })
    }
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext")
            .field("operation_id", &self.operation_id)
            .field("cancellation", &self.cancellation)
            .field("environment", &self.environment)
            .finish_non_exhaustive()
    }
}

/// A fixed [`OperationId`] for tests and examples, which build a
/// [`ToolContext`] without an engine to assign the id.
///
/// The same `n` always gives the same id, and different values of `n` give
/// different ids, so a test can tell several operations apart.
///
/// ```
/// use verona_tools::context::test_operation_id;
///
/// assert_eq!(test_operation_id(7), test_operation_id(7));
/// assert_ne!(test_operation_id(7), test_operation_id(8));
/// ```
#[must_use]
pub fn test_operation_id(n: u64) -> OperationId {
    SequentialIdGen::starting_at(n).next_id()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, PoisonError};
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread::{self, Thread};
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::*;

    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    /// Runs a future to completion on the current thread.
    pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match future.as_mut().poll(&mut cx) {
                Poll::Ready(output) => return output,
                Poll::Pending => thread::park(),
            }
        }
    }

    #[derive(Default)]
    struct CountingWaker(AtomicUsize);

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn cancelled_future_wakes_when_another_thread_cancels() {
        let token = CancellationToken::new();
        let remote = token.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            remote.cancel();
        });
        block_on(token.cancelled());
        assert!(token.is_cancelled());
        canceller.join().expect("canceller thread");
    }

    #[test]
    fn cancelled_future_is_ready_after_cancel() {
        let token = CancellationToken::new();
        token.cancel();
        token.cancel();
        block_on(token.cancelled());
    }

    #[test]
    fn dropped_waiters_are_removed() {
        let token = CancellationToken::new();
        let counter = Arc::new(CountingWaker::default());
        let waker = Waker::from(Arc::clone(&counter));
        let mut cx = Context::from_waker(&waker);
        let mut kept = std::pin::pin!(token.cancelled());
        assert!(kept.as_mut().poll(&mut cx).is_pending());
        {
            let mut first = std::pin::pin!(token.cancelled());
            let mut second = std::pin::pin!(token.cancelled());
            assert!(first.as_mut().poll(&mut cx).is_pending());
            assert!(first.as_mut().poll(&mut cx).is_pending());
            assert!(second.as_mut().poll(&mut cx).is_pending());
        }
        token.cancel();
        // Only the waiter that is still alive is woken.
        assert_eq!(counter.0.load(Ordering::SeqCst), 1);
        assert!(kept.as_mut().poll(&mut cx).is_ready());
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<Progress>>);

    impl ProgressSink for Recorder {
        fn report(&self, progress: Progress) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(progress);
        }
    }

    #[test]
    fn progress_reaches_the_sink() {
        let recorder = Arc::new(Recorder::default());
        let ctx = ToolContext::new(test_operation_id(1)).with_progress(recorder.clone());
        ctx.report_progress(Progress::new(1.0).with_total(4.0).with_message("one"));
        let seen = recorder.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            *seen,
            vec![Progress::new(1.0).with_total(4.0).with_message("one")]
        );
    }

    #[test]
    fn environment_as_reports_missing_and_mismatched_environments() {
        let ctx = ToolContext::new(test_operation_id(1));
        assert!(matches!(
            ctx.environment_as::<String>(),
            Err(ToolError::Failed { .. })
        ));

        let ctx = ctx.with_environment(EnvironmentHandle::new(7_u32));
        assert_eq!(ctx.environment_as::<u32>(), Ok(&7));
        let Err(ToolError::Failed { message }) = ctx.environment_as::<String>() else {
            panic!("expected a type mismatch");
        };
        assert!(message.contains("u32"), "{message}");
    }
}

//! The context a tool call runs in.
//!
//! Owned by #61: Tool trait, registry, metadata, and result model.
//!
//! A [`ToolContext`] carries the [`OperationId`] of the call, a
//! [`CancellationToken`], a [`ProgressSink`] for live updates (#226),
//! and an optional [`EnvironmentHandle`].
//!
//! The execution environment trait lives in `verona-exec`, which depends on
//! this crate, so the handle is type-erased here. A tool that needs the
//! environment asks for the type it expects with
//! [`ToolContext::environment_as`].

use std::any::Any;
use std::fmt;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use serde::{Deserialize, Serialize};
use verona_model::id::{IdGen, OperationId, SequentialIdGen};

use crate::result::ToolError;

mod progress;
pub use progress::ToolTimeouts;

/// A cloneable flag that asks a tool call to stop.
///
/// Every clone shares one flag. Cancelling is sticky: once cancelled, a token
/// stays cancelled. A tool polls [`is_cancelled`](Self::is_cancelled) between
/// steps or awaits [`cancelled`](Self::cancelled) alongside its work.
///
/// ```
/// use verona_tools::context::CancellationToken;
///
/// let token = CancellationToken::new();
/// let seen_by_tool = token.clone();
/// assert!(!seen_by_tool.is_cancelled());
/// token.cancel();
/// assert!(seen_by_tool.is_cancelled());
/// ```
#[derive(Clone, Default)]
pub struct CancellationToken {
    inner: Arc<TokenInner>,
}

#[derive(Default)]
struct TokenInner {
    cancelled: AtomicBool,
    waiters: Mutex<Waiters>,
}

#[derive(Default)]
struct Waiters {
    next_id: u64,
    wakers: Vec<(u64, Waker)>,
}

impl CancellationToken {
    /// A token that is not cancelled.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels the token and wakes every task waiting on it. Cancelling an
    /// already cancelled token does nothing.
    pub fn cancel(&self) {
        if self.inner.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        let wakers = std::mem::take(&mut self.inner.lock_waiters().wakers);
        for (_, waker) in wakers {
            waker.wake();
        }
    }

    /// Whether the token has been cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    /// A future that completes once the token is cancelled.
    pub fn cancelled(&self) -> Cancelled {
        Cancelled {
            token: self.clone(),
            waiter: None,
        }
    }
}

impl TokenInner {
    fn lock_waiters(&self) -> MutexGuard<'_, Waiters> {
        self.waiters.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

/// The future returned by [`CancellationToken::cancelled`].
#[derive(Debug)]
#[must_use = "futures do nothing unless awaited"]
pub struct Cancelled {
    token: CancellationToken,
    waiter: Option<u64>,
}

impl Future for Cancelled {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.token.is_cancelled() {
            return Poll::Ready(());
        }
        let inner = Arc::clone(&self.token.inner);
        let mut waiters = inner.lock_waiters();
        // `cancel` sets the flag before it takes the lock, so checking again
        // under the lock cannot miss a wake-up.
        if self.token.is_cancelled() {
            return Poll::Ready(());
        }
        let waker = cx.waker();
        if let Some(id) = self.waiter {
            if let Some((_, slot)) = waiters.wakers.iter_mut().find(|(w, _)| *w == id)
                && !slot.will_wake(waker)
            {
                slot.clone_from(waker);
            }
        } else {
            let id = waiters.next_id;
            waiters.next_id += 1;
            waiters.wakers.push((id, waker.clone()));
            self.waiter = Some(id);
        }
        Poll::Pending
    }
}

impl Drop for Cancelled {
    fn drop(&mut self) {
        if let Some(id) = self.waiter {
            self.token
                .inner
                .lock_waiters()
                .wakers
                .retain(|(w, _)| *w != id);
        }
    }
}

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
/// use verona_tools::context::{CancellationToken, ToolContext, test_operation_id};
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
    cancellation: CancellationToken,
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
            cancellation: CancellationToken::new(),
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
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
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
    pub const fn cancellation(&self) -> &CancellationToken {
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
    use std::task::Wake;
    use std::thread::{self, Thread};
    use std::time::Duration;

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
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        {
            let mut first = std::pin::pin!(token.cancelled());
            let mut second = std::pin::pin!(token.cancelled());
            assert!(first.as_mut().poll(&mut cx).is_pending());
            assert!(first.as_mut().poll(&mut cx).is_pending());
            assert!(second.as_mut().poll(&mut cx).is_pending());
            assert_eq!(token.inner.lock_waiters().wakers.len(), 2);
        }
        assert!(token.inner.lock_waiters().wakers.is_empty());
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

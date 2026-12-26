//! Keeps an engine's blocking session work off async workers (#793).
//!
//! A session writer commits with synchronous journal appends, which can wait
//! seconds for another process's lock, and its loop does other synchronous
//! work between awaits. [`off_workers`] drives a writer's turn as one Tokio
//! task that polls the turn on the blocking pool, one poll at a time, so each
//! commit still finishes before the writer acts on it. [`run`] runs one
//! blocking operation there, such as an open, a command to an idle writer, a
//! batch of a subscription's journal reads or a tool's read of spilled output.
//!
//! A dedicated thread per writer would also keep this work off the workers,
//! but Tokio could not see that thread working. A paused test clock would
//! then advance while the writer computes, and a runtime shutting down would
//! neither stop the thread nor wait for it. A poll on the blocking pool is
//! work in progress for both.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use futures::task::AtomicWaker;
use tokio::task::{JoinError, JoinHandle};
use verona_protocol::event::{ErrorInfo, ErrorKind};
use verona_types::error::ErrorChain;

/// Blocking work that the runtime dropped because it is shutting down.
#[derive(Debug, thiserror::Error)]
#[error("{what} did not finish")]
pub(crate) struct Unfinished {
    what: &'static str,
    pub(in crate::api) source: JoinError,
}

impl From<Unfinished> for ErrorInfo {
    fn from(error: Unfinished) -> Self {
        Self::new(ErrorKind::Internal, ErrorChain::new(&error).to_string())
    }
}

/// Runs `work` on the blocking pool, under the caller's tracing dispatcher
/// and span. A panic in `work` resumes in the caller.
///
/// # Errors
///
/// When the runtime is shutting down and cannot run `work`. The error says
/// that `what` did not finish.
pub(crate) async fn run<T: Send + 'static>(
    what: &'static str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Unfinished> {
    // A library host can scope its subscriber to a call (see
    // `docs/user-guide.md`). Work moved to another thread must see it.
    let span = verona_log::Span::current();
    let work = tokio::task::spawn_blocking(move || span.in_scope(work));
    joined(what, work).await
}

/// Drives `future` to completion with each of its polls on the blocking
/// pool. What the future does synchronously, such as a journal append,
/// therefore blocks a blocking thread, not a runtime worker. Between polls
/// the calling task waits for the future's waker, as if it polled the
/// future itself. A panic in a poll resumes in the caller.
///
/// # Errors
///
/// When the runtime is shutting down and cannot run the next poll. The
/// future is dropped then.
pub(super) fn off_workers<F>(future: F) -> impl Future<Output = Result<F::Output, Unfinished>>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // Capture the caller before spawn. Restore the scope at each poll and
    // on cancellation. Box the large turn before this future captures it.
    let mut future = Box::pin(verona_log::Span::current().instrument(future));
    async move {
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(Arc::clone(&woken));
        loop {
            let waker = waker.clone();
            let poll = tokio::task::spawn_blocking(move || {
                let poll = future.as_mut().poll(&mut Context::from_waker(&waker));
                (future, poll)
            });
            let (polled, poll) = joined("the session writer", poll).await?;
            if let Poll::Ready(output) = poll {
                return Ok(output);
            }
            future = polled;
            std::future::poll_fn(|cx| woken.ready(cx)).await;
        }
    }
}

async fn joined<T>(what: &'static str, task: JoinHandle<T>) -> Result<T, Unfinished> {
    match task.await {
        Ok(value) => Ok(value),
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(source) => Err(Unfinished { what, source }),
        },
    }
}

/// The waker [`off_workers`] gives the future. It records a wake, which can
/// come during a poll, and wakes the task waiting to poll again.
#[derive(Default)]
struct Woken {
    set: AtomicBool,
    task: AtomicWaker,
}

impl Woken {
    fn ready(&self, cx: &Context<'_>) -> Poll<()> {
        // Register first, so a wake between the two steps is not lost.
        self.task.register(cx.waker());
        if self.set.swap(false, Ordering::AcqRel) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.set.store(true, Ordering::Release);
        self.task.wake();
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::atomic::AtomicUsize, time::Duration};

    use super::*;
    use crate::api::assert_blocking_allowed;

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "the test awaits the sender")]
    async fn every_poll_runs_where_blocking_is_allowed() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let sender = tokio::spawn(async move {
            for value in 0..3 {
                tokio::time::sleep(Duration::from_millis(1)).await;
                tx.send(value).await.unwrap();
            }
        });
        let received = off_workers(async move {
            let mut received = Vec::new();
            assert_blocking_allowed();
            while let Some(value) = rx.recv().await {
                assert_blocking_allowed();
                received.push(value);
                tokio::task::yield_now().await;
            }
            received
        })
        .await
        .unwrap();
        assert_eq!(received, [0, 1, 2]);
        sender.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits the blocked task and aborts the timer"
    )]
    async fn a_blocking_poll_leaves_the_worker_free() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let blocked = tokio::spawn(off_workers(async move {
            // Stands in for a commit waiting on another process's lock.
            released.recv_timeout(Duration::from_secs(10)).unwrap();
        }));
        let ticks = Arc::new(AtomicUsize::new(0));
        let timer = tokio::spawn({
            let ticks = Arc::clone(&ticks);
            async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        // The timer and the blocked future share the only worker.
        tokio::time::timeout(Duration::from_secs(5), async {
            while ticks.load(Ordering::Relaxed) < 10 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a blocking poll held the only worker");
        assert!(!blocked.is_finished());
        release.send(()).unwrap();
        blocked.await.unwrap().unwrap();
        timer.abort();
    }

    #[tokio::test(start_paused = true)]
    #[expect(clippy::disallowed_methods, reason = "the test awaits the other timer")]
    async fn a_paused_clock_waits_for_a_poll_in_progress() {
        let start = tokio::time::Instant::now();
        // A timer the clock could jump to while the first poll works.
        let other = tokio::spawn(tokio::time::sleep(Duration::from_secs(30)));
        off_workers(async {
            std::thread::sleep(Duration::from_millis(50));
            tokio::time::sleep(Duration::from_secs(60)).await;
        })
        .await
        .unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_secs(60) && elapsed < Duration::from_secs(61),
            "the clock advanced while a poll was running: {elapsed:?}"
        );
        other.await.unwrap();
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits the task and reads its panic"
    )]
    async fn a_panic_in_a_poll_resumes_in_the_caller() {
        let panicked = tokio::spawn(off_workers(async {
            tokio::task::yield_now().await;
            panic!("the writer failed");
        }))
        .await
        .unwrap_err()
        .into_panic();
        assert_eq!(panicked.downcast_ref(), Some(&"the writer failed"));
    }
}

//! The process's Tokio runtime (#792).
//!
//! verona-cli builds a Tokio runtime only in this module, and a process builds
//! at most one. Each function fixes the flavor a command needs and how its
//! runtime stops, so call sites cannot drift apart.
//!
//! | Function | Flavor | Commands | Shutdown |
//! | --- | --- | --- | --- |
//! | [`run`] | multi-thread | `run`, `sessions resume`, `tui` | Waits for blocking work, except after Ctrl-C during startup |
//! | [`serve`] | multi-thread | `serve` | Kills running helper commands and does not wait |
//! | [`one_shot`] | current-thread | `commands invoke`, `models discover`, `models refresh`, `decision-eval` | Waits for blocking work |
//! | [`offline`] | current-thread | `doctor`, `models roles`, `models resolve` | Waits for blocking work, except after Ctrl-C |
//!
//! Commands that make no asynchronous calls run without a runtime, unless
//! they resolve provider credentials. For example, `verona credentials` uses
//! the blocking OAuth client, which must not run on a runtime worker.
//!
//! # Ctrl-C
//!
//! A credential helper leads its own process group, so the terminal's Ctrl-C
//! does not reach it, and only a live Verona enforces its deadline (#1181).
//! A command that resolves credentials therefore handles Ctrl-C itself,
//! through [`Interrupt`]. SIGTERM keeps its default action in every command
//! but `serve` and `tui`. The terminal client also receives Ctrl-C as a
//! key while the terminal is in raw mode.
//!
//! # SIGCHLD
//!
//! A program that ignores SIGCHLD passes that on to the programs it becomes
//! or starts. If Verona is one of them, its commands start with the signal
//! ignored as well. Linux also drops the exit status of a command that ends
//! while Verona ignores the signal, and a wait for it fails (#1540). macOS keeps
//! that status. [`build`] therefore gives the signal a handler before Verona
//! starts any command. A command gets the default action, because a handler
//! does not outlast `exec`, so it can wait for its own children too. Code that
//! starts a command runs under one of the functions above.

use std::{
    io,
    pin::pin,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::{Context, Result};
use futures::{FutureExt, StreamExt, stream, stream::BoxStream};
use tokio::runtime::{Builder, Runtime};

use crate::Exit;

/// Set when this process builds its runtime.
static BUILT: AtomicBool = AtomicBool::new(false);

/// The longest that Ctrl-C waits for a step that resolves credentials. The
/// step can be refreshing an OAuth token. That request takes at most 20
/// seconds, and then the new token has to be stored. A slow refresh for
/// another provider that the step starts after Ctrl-C can still be cut off.
const REFRESH_GRACE: Duration = Duration::from_secs(30);

/// The longest that a runtime stopped by Ctrl-C waits for its tasks to be
/// dropped, which kills the processes they own, and for blocking work that
/// was abandoned.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Drives `verona run`, `verona sessions resume` or the terminal client.
///
/// The session writer, tool processes and provider streams run as tasks
/// beside the command's own future, so the runtime has worker threads.
/// Returning drops the runtime, which waits for blocking work that has already
/// started. That work includes writing a remembered approval rule to a
/// settings file and refreshing an OAuth token, and the process must not exit
/// halfway through either. After Ctrl-C stopped a step of [`Interrupt`], the
/// wait is short, because that step has already waited for a token refresh.
///
/// # Errors
///
/// Returns the command's error, or one if the runtime cannot start, this
/// process already built one, or Ctrl-C cannot be handled.
pub(crate) fn run(command: impl AsyncFnOnce(&mut Interrupt) -> Result<Exit>) -> Result<Exit> {
    interruptible(&mut Builder::new_multi_thread(), command)
}

/// Runs `verona serve`, which serves socket clients and session writers
/// concurrently on worker threads.
///
/// Returning shuts the runtime down without waiting for blocking work. Tokio
/// reads standard input on a blocking thread, and that read returns only when
/// the client writes or closes the pipe. After a stop signal the client can
/// keep the pipe open, so waiting could hang the process. The future must
/// therefore settle session writers and connection tasks itself before it
/// returns.
///
/// A credential helper, version check or checkpoint Git may still be running
/// on a blocking thread. That thread enforces its deadline and kills its
/// process group, and it ends with the process, so this kills those commands
/// first.
///
/// Such a thread can still log when this returns. `main` ends the log before
/// the process exits.
///
/// # Errors
///
/// Returns an error if the runtime cannot start or this process already built
/// one.
pub(crate) fn serve<F: Future>(future: F) -> io::Result<F::Output> {
    let runtime = build(&mut Builder::new_multi_thread())?;
    let output = runtime.block_on(future);
    verona_process::stop_runs();
    runtime.shutdown_background();
    Ok(output)
}

/// Runs a command that makes a bounded set of requests and then exits.
///
/// These commands drive one future and start few tasks, so a single thread
/// is enough. Returning drops the runtime, which waits for blocking work that
/// has already started, as in [`run`].
///
/// # Errors
///
/// Returns an error if the runtime cannot start or this process already built
/// one.
pub(crate) fn one_shot<F: Future>(future: F) -> io::Result<F::Output> {
    let runtime = build(&mut Builder::new_current_thread())?;
    Ok(runtime.block_on(future))
}

/// Runs a command that makes no asynchronous calls but resolves provider
/// credentials, which can run a helper command.
///
/// `resolve` does that work and `report` prints its result. Both run on a
/// blocking thread while this one watches for Ctrl-C, which stops `resolve`
/// as [`Interrupt::resolving`] says and abandons `report`. The command then
/// exits with [`Exit::Interrupted`].
///
/// # Errors
///
/// Returns the error of either step, or one if the runtime cannot start, this
/// process already built one, or Ctrl-C cannot be handled.
pub(crate) fn offline<T: Send + 'static>(
    resolve: impl FnOnce() -> Result<T> + Send + 'static,
    report: impl FnOnce(T) -> Result<Exit> + Send + 'static,
) -> Result<Exit> {
    interruptible(&mut Builder::new_current_thread(), async |interrupt| {
        let Some(resolved) = interrupt.resolving(resolve).await? else {
            return Ok(Exit::Interrupted);
        };
        let exit = interrupt.until(blocking(move || report(resolved))).await?;
        Ok(exit.unwrap_or(Exit::Interrupted))
    })
}

/// Runs `command` on a new runtime and stops the runtime as the last use of
/// its [`Interrupt`] asks.
fn interruptible(
    builder: &mut Builder,
    command: impl AsyncFnOnce(&mut Interrupt) -> Result<Exit>,
) -> Result<Exit> {
    let runtime = build(builder)?;
    let (exit, grace) = runtime.block_on(async {
        let mut interrupt = Interrupt::listen().context("listening for Ctrl-C")?;
        let exit = command(&mut interrupt).await;
        anyhow::Ok((exit, interrupt.grace))
    })?;
    if let Some(grace) = grace {
        runtime.shutdown_timeout(grace);
    }
    exit
}

/// Ctrl-C, for the command that it ends.
///
/// Creating this replaces the signal's default action for the rest of the
/// process, so from then on Ctrl-C ends nothing by itself. Every wait of the
/// command goes through [`resolving`](Self::resolving) or
/// [`until`](Self::until), or watches [`pressed`](Self::pressed). A command
/// that first waits for a prompt reads it before building its runtime.
/// The default action then still ends it. The fullscreen client handles
/// both terminal events and signals inside the runtime instead.
pub(crate) struct Interrupt {
    presses: BoxStream<'static, ()>,
    /// Set when Ctrl-C stopped a step: how long the runtime then waits for
    /// what the step left behind.
    grace: Option<Duration>,
}

impl Interrupt {
    fn listen() -> io::Result<Self> {
        #[cfg(unix)]
        let mut signal = {
            use tokio::signal::unix::{SignalKind, signal};
            signal(SignalKind::interrupt())?
        };
        #[cfg(windows)]
        let mut signal = tokio::signal::windows::ctrl_c()?;
        Ok(Self::on(stream::poll_fn(move |cx| signal.poll_recv(cx))))
    }

    fn on(presses: impl futures::Stream<Item = ()> + Send + 'static) -> Self {
        Self {
            presses: presses.boxed(),
            grace: None,
        }
    }

    /// Keep listening for both terminal input and signals while a live
    /// opening is pending. Forward exit requests to its setup interrupt.
    pub(crate) fn forwarded() -> (tokio::sync::mpsc::Sender<()>, Self) {
        let (send, mut receive) = tokio::sync::mpsc::channel(2);
        (
            send,
            Self::on(stream::poll_fn(move |cx| receive.poll_recv(cx))),
        )
    }

    /// A forwarded interrupt has the same shutdown deadline as if this
    /// listener had driven the setup directly.
    pub(crate) fn finish_forwarding(&mut self, setup: &Self) {
        if setup.grace.is_some() {
            self.grace = setup.grace;
        }
    }

    /// An interrupt that never comes, for tests that drive a command.
    #[cfg(test)]
    pub(crate) fn never() -> Self {
        Self::on(stream::pending())
    }

    /// Waits for Ctrl-C. A press since the last call counts, so none is lost
    /// between two waits.
    pub(crate) async fn pressed(&mut self) {
        self.presses.next().await;
    }

    /// Runs `step`, or drops it and returns `None` when Ctrl-C comes first.
    ///
    /// Dropping a step kills the processes it owns, such as MCP servers.
    /// Blocking work that it started is abandoned, so `step` must not refresh
    /// a token.
    ///
    /// # Errors
    ///
    /// Returns the step's error.
    pub(crate) async fn until<T>(
        &mut self,
        step: impl Future<Output = Result<T>>,
    ) -> Result<Option<T>> {
        if let Some(output) = self.unless_pressed(step).await {
            return output.map(Some);
        }
        verona_process::stop_runs();
        self.grace = Some(STOP_GRACE);
        Ok(None)
    }

    /// Waits for `step`, or returns `None` when Ctrl-C comes first. After a
    /// Ctrl-C that came before this call, `step` does not start. A prompt, for
    /// example, is then not submitted.
    async fn unless_pressed<T>(&mut self, step: impl Future<Output = T>) -> Option<T> {
        if self.pressed().now_or_never().is_some() {
            return None;
        }
        tokio::select! {
            // If `step` ends as Ctrl-C comes, its output counts. The next wait
            // sees Ctrl-C, so a turn that has just started is interrupted.
            biased;
            output = step => Some(output),
            () = self.pressed() => None,
        }
    }

    /// Runs `step`, which resolves credentials, on a blocking thread. Returns
    /// `None` when Ctrl-C comes first.
    ///
    /// Credentials can be resolved only there, because reqwest's blocking
    /// client panics on a runtime worker. A blocking step cannot be dropped,
    /// so Ctrl-C kills the helper command that is running, refuses to start
    /// another and waits for the step to end. A token refresh that has
    /// started therefore finishes. A second Ctrl-C ends the wait, and so does
    /// [`REFRESH_GRACE`], in case the step waits for something else, such as
    /// a keychain prompt.
    ///
    /// # Errors
    ///
    /// Returns the step's error, unless Ctrl-C came first.
    pub(crate) async fn resolving<T: Send + 'static>(
        &mut self,
        step: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<Option<T>> {
        let mut step = pin!(blocking(step));
        tokio::select! {
            biased;
            output = &mut step => return output.map(Some),
            () = self.pressed() => {}
        }
        verona_process::stop_runs();
        self.settle(step).await;
        // Nothing else has started, so there is nothing more to wait for.
        self.grace = Some(Duration::ZERO);
        Ok(None)
    }

    /// Waits for a step that Ctrl-C stopped. Its result no longer matters.
    async fn settle(&mut self, step: impl Future) {
        tokio::select! {
            biased;
            _ = step => {}
            () = self.pressed() => {}
            () = tokio::time::sleep(REFRESH_GRACE) => {}
        }
    }
}

/// Runs one blocking step on Tokio's blocking pool and waits for it without
/// holding the calling task. A panic in the step resumes on the caller, as it
/// would if the step ran inline.
///
/// # Errors
///
/// Returns the step's error.
pub(crate) async fn blocking<T: Send + 'static>(
    step: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    match tokio::task::spawn_blocking(step).await {
        Ok(result) => result,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => Err(error).context("running a blocking step"),
        },
    }
}

fn build(builder: &mut Builder) -> io::Result<Runtime> {
    claim(&BUILT)?;
    let runtime = builder.enable_all().build()?;
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let _entered = runtime.enter();
        // Tokio keeps its handler after the listener is dropped.
        drop(signal(SignalKind::child())?);
    }
    Ok(runtime)
}

/// Records that a runtime exists, or fails if one already did.
fn claim(built: &AtomicBool) -> io::Result<()> {
    if built.swap(true, Ordering::SeqCst) {
        return Err(io::Error::other(
            "this process already built its Tokio runtime",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_claims_one_runtime() {
        let built = AtomicBool::new(false);
        claim(&built).unwrap();
        let second = claim(&built).unwrap_err();
        assert!(second.to_string().contains("already built"), "{second}");
    }

    // These tests call `unless_pressed` and `settle`, because `until` and
    // `resolving` shut down `verona_process::run` for the rest of the process.

    /// How long a stopped step is waited for, on a clock that skips ahead.
    async fn settling(
        presses: impl futures::Stream<Item = ()> + Send + 'static,
        step: impl Future,
    ) -> Duration {
        let start = tokio::time::Instant::now();
        Interrupt::on(presses).settle(step).await;
        start.elapsed()
    }

    #[tokio::test]
    async fn a_step_does_not_start_after_a_press_that_no_wait_has_seen() {
        let press = stream::iter([()]).chain(stream::pending());
        let mut interrupt = Interrupt::on(press);
        let mut started = false;
        assert!(
            interrupt
                .unless_pressed(async { started = true })
                .await
                .is_none()
        );
        assert!(!started);
        // That used the press up.
        assert_eq!(interrupt.unless_pressed(async { 1 }).await, Some(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_step_is_waited_for_until_it_ends_or_a_token_refresh_must_have() {
        let refresh = Duration::from_secs(20);
        let waited = settling(stream::pending(), tokio::time::sleep(refresh)).await;
        assert_eq!(waited, refresh);
        let waited = settling(stream::pending(), std::future::pending::<()>()).await;
        assert_eq!(waited, REFRESH_GRACE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_second_press_ends_the_wait_for_a_stopped_step() {
        let after = Duration::from_secs(1);
        let press = stream::once(tokio::time::sleep(after)).chain(stream::pending());
        let waited = settling(press, std::future::pending::<()>()).await;
        assert_eq!(waited, after);
    }
}

//! The process host for the session wire protocol (#295, #1071, #1283).

mod acp;

use crate::{
    Exit,
    args::{ConfigOverride, LoggingArgs, OverrideParser, RunArgs},
    run::{ServerEngine, ServerError},
    settings,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use clap::Args;
use std::{
    path::PathBuf,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::Mutex;
use verona_config::{
    paths::{ProjectDataPaths, StorageLayout},
    personal::ProjectIdentity,
};
use verona_core::api::{Engine, SessionHandle};
use verona_model::id::SessionId;
use verona_protocol::{
    command::{ClientCommand, Command},
    event::{ErrorInfo, ErrorKind, Rejection},
    wire::{self, Subscribe, Subscription, WireEngine},
};

#[derive(Debug, Args)]
pub(crate) struct ServeArgs {
    /// Read JSON-RPC on standard input and write replies and events to standard output (default).
    #[arg(long, conflicts_with = "socket")]
    stdio: bool,

    /// Speak Agent Client Protocol v1 on stdio for an editor client.
    #[arg(long, conflicts_with = "socket")]
    acp: bool,

    /// Listen on a same-user Unix socket at this path.
    #[arg(long, value_name = "PATH")]
    socket: Option<PathBuf>,

    /// Serve the project containing this directory.
    #[arg(short = 'C', long, value_name = "DIR")]
    cwd: Option<PathBuf>,

    /// Override a configuration value. Repeatable.
    #[arg(short = 'c', long, value_name = "KEY=VALUE", value_parser = OverrideParser)]
    config: Vec<ConfigOverride>,
}

pub(crate) fn run(args: &ServeArgs, logging: &LoggingArgs) -> Result<Exit> {
    // Every connection shares this process. Keep subscriber setup lazy so a
    // failed first engine build can be retried after credentials are fixed.
    verona_log::install_strict()?;
    let cwd = settings::working_directory(args.cwd.as_deref())?;
    let project = StorageLayout::from_env()?.project_data(&ProjectIdentity::resolve(&cwd)?)?;
    let host = Arc::new(Host {
        project,
        args: RunArgs {
            cwd: Some(cwd.clone().into_path_buf()),
            config: args.config.clone(),
            ..RunArgs::default()
        },
        logging: logging.clone(),
        engine: BuildCell::new(),
    });
    crate::runtime::serve(async {
        let stop = stop_signal()?;
        let result = if let Some(path) = &args.socket {
            listen(&host, path, stop).await
        } else if args.acp {
            tokio::select! {
                result = verona_acp::serve_stdio(Arc::clone(&host), cwd.as_path()) =>
                    result.map(|()| Exit::Success),
                result = stop => result,
            }
        } else {
            tokio::select! {
                result = wire::serve_stdio(&*host) => match result {
                    Ok(()) => Ok(Exit::Success),
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(Exit::Success),
                    Err(error) => Err(error),
                },
                result = stop => result,
            }
        };
        let suspended = match host.engine.get() {
            Some(server) => server.engine.suspend().await,
            None => Ok(()),
        };
        // Connection tasks have ended and `suspend` settled the session
        // writers, as `runtime::serve` requires before it stops the runtime.
        stopped(result, suspended)
    })?
}

/// The result of a server that has stopped. If it failed and a session then
/// did not stop cleanly either, the error tells both (#1507).
fn stopped(served: std::io::Result<Exit>, suspended: Result<(), ErrorInfo>) -> Result<Exit> {
    let served = served.context("serving session protocol");
    let Err(unsettled) = suspended else {
        return served;
    };
    Err(match served {
        Ok(_) => anyhow::anyhow!("{}", unsettled.message),
        Err(failure) => failure.context(format!(
            "could not stop the sessions ({}) after an earlier failure",
            unsettled.message
        )),
    })
}

struct Host {
    project: ProjectDataPaths,
    args: RunArgs,
    logging: LoggingArgs,
    /// Built by the first request that opens a writer. A successful build is
    /// kept until the server stops, unless it can only resume sessions and a
    /// request needs more. A failed build is not kept, so the user can fix
    /// configuration, checkout trust, credentials or an MCP server and open
    /// again without restarting the server.
    engine: BuildCell<ServerEngine, Refusal>,
}

/// Why a build failed, and the session that it was for. `None` is a new one.
#[derive(Clone)]
struct Refusal {
    error: ServerError,
    session: Option<SessionId>,
}

impl Host {
    /// The engine for `command`. Builds one if no build has succeeded yet, or
    /// if the last one cannot open the session (#1283). Concurrent opens wait
    /// for one build and share its result, except an error that concerns only
    /// the session of another open. If the open running the build is
    /// cancelled, for example because its client disconnected, the next
    /// waiting open builds it again.
    async fn engine(&self, command: &ClientCommand) -> Result<Engine, ErrorInfo> {
        let session = match command.command {
            Command::ResumeSession { session } => Some(session),
            // Also a command that opens nothing, which the engine rejects.
            _ => None,
        };
        self.engine
            .get_or_build(
                |server| server.opens(session),
                |refusal| !refusal.error.session_only || refusal.session == session,
                |previous| async move {
                    ServerEngine::build(&self.args, &self.logging, session, previous)
                        .await
                        .map_err(|error| Refusal { error, session })
                },
            )
            .await
            .map(|server| server.engine)
            .map_err(|refusal| refusal.error.info)
    }
}

/// A value built on first use that keeps a successful build but not a failed
/// one.
///
/// Callers that arrive while a build runs wait for it and share its result,
/// error included, and the first caller after a failure builds again. A caller
/// that the result does not suit builds again too, and a successful build
/// replaces the last one.
/// `tokio::sync::OnceCell::get_or_try_init` also drops a failed build, but
/// each caller that waited for it would then run a build of its own in turn,
/// so the last of several opens behind an MCP server that times out would
/// wait for every timeout.
struct BuildCell<T, E> {
    // Held only to clone or replace the value.
    value: RwLock<Option<T>>,
    /// Locked while a build runs. Records the latest failed build.
    build: Mutex<Option<Failure<E>>>,
    /// How many builds have failed. A caller reads it before waiting for
    /// `build`, so it can tell a failure that happened while it waited from
    /// one that happened before it arrived.
    failures: AtomicU64,
}

/// A failed build.
struct Failure<E> {
    /// The value of [`BuildCell::failures`] after this failure.
    number: u64,
    error: E,
}

impl<T: Clone + Send + Sync + 'static, E: Clone + Send> BuildCell<T, E> {
    fn new() -> Self {
        Self {
            value: RwLock::new(None),
            build: Mutex::new(None),
            failures: AtomicU64::new(0),
        }
    }

    /// The value of the last build that succeeded.
    fn get(&self) -> Option<T> {
        self.value
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns the value if it `suits` the caller, and otherwise runs `build`
    /// with the value to replace. A caller that finds another build running
    /// waits for it and returns its value, if that suits the caller, or its
    /// error, if that `applies` to the caller. If the caller running a build is
    /// cancelled, the next waiting caller runs `build` itself.
    async fn get_or_build<S, B>(
        &self,
        suits: impl Fn(T) -> S + Send + Sync,
        applies: impl Fn(&E) -> bool + Send + Sync,
        build: impl FnOnce(Option<T>) -> B + Send,
    ) -> Result<T, E>
    where
        S: Future<Output = bool> + Send,
        B: Future<Output = Result<T, E>> + Send,
    {
        let seen = self.failures.load(Ordering::Acquire);
        if let Some(value) = self.get()
            && suits(value.clone()).await
        {
            return Ok(value);
        }
        let mut latest = self.build.lock().await;
        let value = self.get();
        if let Some(value) = &value
            && suits(value.clone()).await
        {
            return Ok(value.clone());
        }
        if let Some(failure) = latest.as_ref()
            && failure.number > seen
            && applies(&failure.error)
        {
            return Err(failure.error.clone());
        }
        match build(value).await {
            Ok(value) => {
                let replaced = self
                    .value
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .replace(value.clone());
                if replaced.is_some() {
                    // Dropping an engine closes its databases, which blocks.
                    tokio::task::spawn_blocking(move || drop(replaced));
                }
                Ok(value)
            }
            Err(error) => {
                let number = self.failures.fetch_add(1, Ordering::AcqRel) + 1;
                *latest = Some(Failure {
                    number,
                    error: error.clone(),
                });
                Err(error)
            }
        }
    }
}

#[async_trait]
impl WireEngine for Host {
    type Session = SessionHandle;

    fn interactive_questions(&self) -> bool {
        true
    }

    fn interactive_approvals(&self) -> bool {
        true
    }

    async fn open(&self, command: ClientCommand) -> Result<Self::Session, Rejection> {
        let engine = self.engine(&command).await.map_err(|error| {
            Rejection::new(command.id.clone(), command.command.session(), error)
        })?;
        engine.open(command).await
    }

    async fn subscribe(
        &self,
        request: Subscribe,
        approvals: bool,
    ) -> Result<Subscription<Self::Session>, ErrorInfo> {
        match self.engine.get() {
            Some(server) => server.engine.subscribe(request, approvals).await,
            None => Engine::replay(self.project.dir(), request).await,
        }
    }
}

#[cfg(unix)]
fn stop_signal() -> std::io::Result<impl Future<Output = std::io::Result<Exit>>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => Ok(Exit::Interrupted),
            _ = terminate.recv() => Ok(Exit::Success),
        }
    })
}

#[cfg(not(unix))]
fn stop_signal() -> std::io::Result<impl Future<Output = std::io::Result<Exit>>> {
    Ok(async { tokio::signal::ctrl_c().await.map(|()| Exit::Interrupted) })
}

#[cfg(unix)]
enum ClientWarning {
    Disconnected(std::io::ErrorKind),
    Task { cancelled: bool, panicked: bool },
}

// Opening or writing a log can block. One lazy worker keeps the listener
// responsive even when the destination is a pipe with no reader. Never queue
// an error object or panic payload. A later engine open reports setup errors
// to its caller and retries installation.
#[cfg(unix)]
fn socket_warnings(logging: LoggingArgs) -> tokio::sync::mpsc::Sender<ClientWarning> {
    let (sender, mut warnings) = tokio::sync::mpsc::channel(64);
    tokio::task::spawn_blocking(move || {
        while let Some(warning) = warnings.blocking_recv() {
            if crate::run::server_logging(&logging).is_err() {
                continue;
            }
            match warning {
                ClientWarning::Disconnected(failure) => {
                    verona_log::warn!("client disconnected"; failure);
                }
                ClientWarning::Task {
                    cancelled,
                    panicked,
                } => {
                    verona_log::warn!("client task failed"; cancelled, panicked);
                }
            }
        }
    });
    sender
}

#[cfg(unix)]
async fn listen(
    host: &Arc<Host>,
    path: &std::path::Path,
    stop: impl Future<Output = std::io::Result<Exit>>,
) -> std::io::Result<Exit> {
    let listener = wire::LocalListener::bind(path)?;
    let mut connections = tokio::task::JoinSet::new();
    let mut warnings = None;
    tokio::pin!(stop);
    let result = loop {
        tokio::select! {
            result = &mut stop => break result,
            client = listener.accept() => {
                let stream = match client { Ok(stream) => stream, Err(err) => break Err(err) };
                let host = Arc::clone(host);
                connections.spawn(async move {
                    let (read, write) = tokio::io::split(stream);
                    wire::serve(&*host, read, write).await
                });
            }
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                let warning = match result {
                    Ok(Ok(())) => continue,
                    Ok(Err(error)) => ClientWarning::Disconnected(error.kind()),
                    Err(error) => ClientWarning::Task {
                        cancelled: error.is_cancelled(),
                        panicked: error.is_panic(),
                    },
                };
                let sender = warnings.get_or_insert_with(|| socket_warnings(host.logging.clone()));
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "diagnostics are best effort when a slow sink fills the queue"
                )]
                let _ = sender.try_send(warning);
            }
        }
    };
    drop(listener);
    connections.shutdown().await;
    result
}

#[cfg(not(unix))]
async fn listen(
    _: &Arc<Host>,
    _: &std::path::Path,
    _: impl Future<Output = std::io::Result<Exit>>,
) -> std::io::Result<Exit> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "local sockets require Unix",
    ))
}

#[cfg(test)]
mod tests {
    use super::{BuildCell, stopped};
    use crate::Exit;
    use futures::poll;
    use std::{
        pin::pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tokio::sync::watch;
    use verona_protocol::event::{ErrorInfo, ErrorKind};

    #[test]
    fn a_server_that_fails_and_cannot_stop_its_sessions_tells_both() {
        let served = || Err(std::io::Error::other("accept failed"));
        let unsettled = || Err(ErrorInfo::new(ErrorKind::Storage, "disk full"));
        for (served, suspended, expected) in [
            (served(), Ok(()), "serving session protocol: accept failed"),
            (Ok(Exit::Success), unsettled(), "disk full"),
            (
                served(),
                unsettled(),
                "could not stop the sessions (disk full) after an earlier failure: \
                 serving session protocol: accept failed",
            ),
        ] {
            let error = stopped(served, suspended).unwrap_err();
            assert_eq!(format!("{error:#}"), expected);
        }
        let exit = stopped(Ok(Exit::Interrupted), Ok(())).unwrap();
        assert_eq!(exit, Exit::Interrupted);
    }

    impl<T: Clone + Send + Sync + 'static, E: Clone + Send> BuildCell<T, E> {
        /// For callers that every value and every error suits.
        async fn any<F: Future<Output = Result<T, E>> + Send>(
            &self,
            build: impl FnOnce() -> F + Send,
        ) -> Result<T, E> {
            self.get_or_build(|_| std::future::ready(true), |_| true, |_| build())
                .await
        }
    }

    /// Counts a run, then finishes with `outcome` once `gate` opens.
    async fn build(
        runs: &AtomicUsize,
        mut gate: watch::Receiver<bool>,
        outcome: Result<u32, &'static str>,
    ) -> Result<u32, &'static str> {
        runs.fetch_add(1, Ordering::SeqCst);
        #[expect(
            clippy::let_underscore_must_use,
            reason = "a dropped gate counts as open"
        )]
        let _ = gate.wait_for(|open| *open).await;
        outcome
    }

    #[tokio::test]
    async fn a_failed_build_is_not_kept_and_a_successful_one_is() {
        let cell = BuildCell::new();
        let runs = AtomicUsize::new(0);
        let (_open, gate) = watch::channel(true);
        let failed = cell.any(|| build(&runs, gate.clone(), Err("broken")));
        assert_eq!(failed.await, Err("broken"));
        assert_eq!(cell.get(), None);
        let built = cell.any(|| build(&runs, gate.clone(), Ok(1)));
        assert_eq!(built.await, Ok(1));
        let kept = cell.any(|| build(&runs, gate.clone(), Ok(2)));
        assert_eq!(kept.await, Ok(1));
        assert_eq!(cell.get(), Some(1));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn callers_that_wait_for_a_build_share_its_result() {
        for outcome in [Err("broken"), Ok(1)] {
            let cell = BuildCell::new();
            let runs = AtomicUsize::new(0);
            let (open, gate) = watch::channel(false);
            let mut first = pin!(cell.any(|| build(&runs, gate.clone(), outcome)));
            let mut second = pin!(cell.any(|| build(&runs, gate.clone(), Ok(2))));
            assert!(poll!(first.as_mut()).is_pending());
            assert!(poll!(second.as_mut()).is_pending());
            open.send_replace(true);
            assert_eq!(first.await, outcome);
            assert_eq!(second.await, outcome);
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            // A caller that arrives later builds again only after a failure.
            let later = cell.any(|| build(&runs, gate.clone(), Ok(3)));
            assert_eq!(later.await, Ok(outcome.unwrap_or(3)));
        }
    }

    #[tokio::test]
    async fn a_waiting_caller_builds_if_the_running_build_is_cancelled() {
        let cell = BuildCell::new();
        let runs = AtomicUsize::new(0);
        let (open, gate) = watch::channel(false);
        let mut first = Box::pin(cell.any(|| build(&runs, gate.clone(), Ok(1))));
        let mut second = pin!(cell.any(|| build(&runs, gate.clone(), Ok(2))));
        assert!(poll!(first.as_mut()).is_pending());
        assert!(poll!(second.as_mut()).is_pending());
        drop(first);
        open.send_replace(true);
        assert_eq!(second.await, Ok(2));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// Opens `need` with a value that suits only the same need.
    async fn open(
        cell: &BuildCell<u32, (u32, &'static str)>,
        need: u32,
        runs: &AtomicUsize,
        gate: watch::Receiver<bool>,
        outcome: Result<u32, &'static str>,
    ) -> Result<u32, (u32, &'static str)> {
        cell.get_or_build(
            |value| std::future::ready(value == need),
            |(failed, _)| *failed == need,
            |_| async move { build(runs, gate, outcome).await.map_err(|e| (need, e)) },
        )
        .await
    }

    #[tokio::test]
    async fn a_waiting_caller_builds_if_the_result_is_for_another_need() {
        for outcome in [Err("broken"), Ok(1)] {
            let cell = BuildCell::new();
            let runs = AtomicUsize::new(0);
            let (gate, opened) = watch::channel(false);
            let mut first = pin!(open(&cell, 1, &runs, opened.clone(), outcome));
            let mut same = pin!(open(&cell, 1, &runs, opened.clone(), Ok(1)));
            let mut other = pin!(open(&cell, 2, &runs, opened.clone(), Ok(2)));
            assert!(poll!(first.as_mut()).is_pending());
            assert!(poll!(same.as_mut()).is_pending());
            assert!(poll!(other.as_mut()).is_pending());
            gate.send_replace(true);
            let result = outcome.map_err(|error| (1, error));
            assert_eq!(first.await, result);
            assert_eq!(same.await, result);
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            assert_eq!(other.await, Ok(2));
            assert_eq!(cell.get(), Some(2));
            assert_eq!(runs.load(Ordering::SeqCst), 2);
        }
    }

    /// Sends the thread that drops it.
    struct Dropped(tokio::sync::mpsc::UnboundedSender<std::thread::ThreadId>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.send(std::thread::current().id()).expect("receiver");
        }
    }

    #[tokio::test]
    async fn a_replaced_value_is_dropped_on_a_blocking_thread() {
        let (first, mut dropped) = tokio::sync::mpsc::unbounded_channel();
        let (second, _kept) = tokio::sync::mpsc::unbounded_channel();
        let cell = BuildCell::<_, ()>::new();
        for sender in [first, second] {
            let build = |_| std::future::ready(Ok(Arc::new(Dropped(sender))));
            let opened = cell.get_or_build(|_| std::future::ready(false), |()| true, build);
            assert!(opened.await.is_ok());
        }
        assert_ne!(dropped.recv().await, Some(std::thread::current().id()));
        assert!(dropped.recv().await.is_none());
    }
}

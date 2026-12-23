//! The process host for the session wire protocol (#295, #1071).

mod acp;

use crate::{
    Exit,
    args::{ConfigOverride, LoggingArgs, OverrideParser, RunArgs},
    settings,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use clap::Args;
use std::{
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::Mutex;
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_core::api::{Engine, SessionHandle};
use verona_protocol::{
    command::ClientCommand,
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
        project: project.dir().to_owned(),
        args: RunArgs {
            cwd: Some(cwd.clone()),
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
                result = verona_acp::serve_stdio(host.clone(), &cwd) =>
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
        if let Some(engine) = host.engine.get() {
            engine
                .suspend()
                .await
                .map_err(|err| anyhow::anyhow!("{}", err.message))?;
        }
        // Connection tasks have ended and `suspend` settled the session
        // writers, as `runtime::serve` requires before it stops the runtime.
        result.context("serving session protocol")
    })?
}

struct Host {
    project: PathBuf,
    args: RunArgs,
    logging: LoggingArgs,
    /// Built by the first request that opens a writer. A successful build is
    /// kept until the server stops. A failed build is not, so the user can
    /// fix configuration, checkout trust, credentials or an MCP server and
    /// open again without restarting the server.
    engine: BuildCell<Engine, String>,
}

impl Host {
    /// Builds the engine if no build has succeeded yet. Concurrent opens wait
    /// for one build and share its result. If the open running the build is
    /// cancelled, for example because its client disconnected, the next
    /// waiting open builds it again.
    ///
    /// A failed build is reported as [`ErrorKind::Internal`] with its error
    /// chain. Most failures come from the host's setup rather than from the
    /// command, so `InvalidCommand` would blame the client, and the protocol
    /// has no kind for configuration.
    async fn engine(&self) -> Result<&Engine, ErrorInfo> {
        self.engine
            .get_or_build(|| async {
                crate::run::server_engine(&self.args, &self.logging)
                    .await
                    .map_err(|err| format!("{err:#}"))
            })
            .await
            .map_err(|message| ErrorInfo::new(ErrorKind::Internal, message))
    }
}

/// A value built on first use that keeps a successful build but not a failed
/// one.
///
/// Callers that arrive while a build runs wait for it and share its result,
/// error included, and the first caller after a failure builds again.
/// `tokio::sync::OnceCell::get_or_try_init` also drops a failed build, but
/// each caller that waited for it would then run a build of its own in turn,
/// so the last of several opens behind an MCP server that times out would
/// wait for every timeout.
struct BuildCell<T, E> {
    value: OnceLock<T>,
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

impl<T, E: Clone> BuildCell<T, E> {
    fn new() -> Self {
        Self {
            value: OnceLock::new(),
            build: Mutex::new(None),
            failures: AtomicU64::new(0),
        }
    }

    /// The value, if a build has succeeded.
    fn get(&self) -> Option<&T> {
        self.value.get()
    }

    /// Returns the value, running `build` if no build has succeeded. A caller
    /// that finds another build running waits for it and returns its value or
    /// its error. If the caller running a build is cancelled, the next waiting
    /// caller runs `build` itself.
    async fn get_or_build<F, Fut>(&self, build: F) -> Result<&T, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        if let Some(value) = self.value.get() {
            return Ok(value);
        }
        let seen = self.failures.load(Ordering::Acquire);
        let mut latest = self.build.lock().await;
        if let Some(value) = self.value.get() {
            return Ok(value);
        }
        if let Some(failure) = latest.as_ref().filter(|failure| failure.number > seen) {
            return Err(failure.error.clone());
        }
        match build().await {
            Ok(value) => Ok(self.value.get_or_init(|| value)),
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
        let engine = self.engine().await.map_err(|error| {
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
            Some(engine) => engine.subscribe(request, approvals).await,
            None => Engine::replay(&self.project, request).await,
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
            if crate::run::socket_logging(&logging).is_err() {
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
                // Diagnostics are best effort when a slow sink fills the queue.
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
    use super::BuildCell;
    use futures::poll;
    use std::{
        pin::pin,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::sync::watch;

    /// Counts a run, then finishes with `outcome` once `gate` opens.
    async fn build(
        runs: &AtomicUsize,
        mut gate: watch::Receiver<bool>,
        outcome: Result<u32, &'static str>,
    ) -> Result<u32, &'static str> {
        runs.fetch_add(1, Ordering::SeqCst);
        let _ = gate.wait_for(|open| *open).await;
        outcome
    }

    #[tokio::test]
    async fn a_failed_build_is_not_kept_and_a_successful_one_is() {
        let cell = BuildCell::new();
        let runs = AtomicUsize::new(0);
        let (_open, gate) = watch::channel(true);
        let failed = cell.get_or_build(|| build(&runs, gate.clone(), Err("broken")));
        assert_eq!(failed.await, Err("broken"));
        assert_eq!(cell.get(), None);
        let built = cell.get_or_build(|| build(&runs, gate.clone(), Ok(1)));
        assert_eq!(built.await, Ok(&1));
        let kept = cell.get_or_build(|| build(&runs, gate.clone(), Ok(2)));
        assert_eq!(kept.await, Ok(&1));
        assert_eq!(cell.get(), Some(&1));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn callers_that_wait_for_a_build_share_its_result() {
        for outcome in [Err("broken"), Ok(1)] {
            let cell = BuildCell::new();
            let runs = AtomicUsize::new(0);
            let (open, gate) = watch::channel(false);
            let mut first = pin!(cell.get_or_build(|| build(&runs, gate.clone(), outcome)));
            let mut second = pin!(cell.get_or_build(|| build(&runs, gate.clone(), Ok(2))));
            assert!(poll!(first.as_mut()).is_pending());
            assert!(poll!(second.as_mut()).is_pending());
            open.send_replace(true);
            assert_eq!(first.await.copied(), outcome);
            assert_eq!(second.await.copied(), outcome);
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            // A caller that arrives later builds again only after a failure.
            let later = cell.get_or_build(|| build(&runs, gate.clone(), Ok(3)));
            assert_eq!(later.await.copied(), Ok(outcome.unwrap_or(3)));
        }
    }

    #[tokio::test]
    async fn a_waiting_caller_builds_if_the_running_build_is_cancelled() {
        let cell = BuildCell::new();
        let runs = AtomicUsize::new(0);
        let (open, gate) = watch::channel(false);
        let mut first = Box::pin(cell.get_or_build(|| build(&runs, gate.clone(), Ok(1))));
        let mut second = pin!(cell.get_or_build(|| build(&runs, gate.clone(), Ok(2))));
        assert!(poll!(first.as_mut()).is_pending());
        assert!(poll!(second.as_mut()).is_pending());
        drop(first);
        open.send_replace(true);
        assert_eq!(second.await, Ok(&2));
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }
}

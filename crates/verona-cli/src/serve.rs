//! The process host for the session wire protocol (#295).

mod acp;

use crate::{
    Exit,
    args::{ConfigOverride, LoggingArgs, RunArgs},
    settings,
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use clap::Args;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::OnceCell;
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
    #[arg(short = 'c', long, value_name = "KEY=VALUE")]
    config: Vec<ConfigOverride>,
}

pub(crate) fn run(args: &ServeArgs, logging: &LoggingArgs) -> Result<Exit> {
    let cwd = settings::working_directory(args.cwd.as_deref())?;
    let project = StorageLayout::from_env()?.project_data(&ProjectIdentity::resolve(&cwd)?);
    let host = Arc::new(Host {
        project: project.dir().to_owned(),
        args: RunArgs {
            cwd: Some(cwd.clone()),
            config: args.config.clone(),
            ..RunArgs::default()
        },
        logging: logging.clone(),
        engine: OnceCell::new(),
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
        if let Some(Ok(engine)) = host.engine.get() {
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
    /// Built by the first request that opens a writer. A failed build is kept,
    /// so later opens report the same error.
    engine: OnceCell<Result<Engine, String>>,
}

impl Host {
    /// Builds the engine on first use. Concurrent first opens wait for one
    /// build. If the open running the build is cancelled, for example because
    /// its client disconnected, the next waiting open builds it again.
    async fn engine(&self) -> Result<&Engine, ErrorInfo> {
        self.engine
            .get_or_init(|| async {
                crate::run::server_engine(&self.args, &self.logging)
                    .await
                    .map_err(|err| format!("{err:#}"))
            })
            .await
            .as_ref()
            .map_err(|message| ErrorInfo::new(ErrorKind::Internal, message.clone()))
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

    fn subscribe(
        &self,
        request: Subscribe,
        approvals: bool,
    ) -> Result<Subscription<Self::Session>, ErrorInfo> {
        match self.engine.get() {
            Some(Ok(engine)) => engine.subscribe(request, approvals),
            _ => Engine::replay(&self.project, request),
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
#[expect(
    clippy::print_stderr,
    reason = "socket clients never see stderr, so client failures are reported there"
)]
async fn listen(
    host: &Arc<Host>,
    path: &std::path::Path,
    stop: impl Future<Output = std::io::Result<Exit>>,
) -> std::io::Result<Exit> {
    let listener = wire::LocalListener::bind(path)?;
    let mut connections = tokio::task::JoinSet::new();
    tokio::pin!(stop);
    let result = loop {
        tokio::select! {
            result = &mut stop => break result,
            client = listener.accept() => {
                let stream = match client { Ok(stream) => stream, Err(err) => break Err(err) };
                let host = Arc::clone(host);
                connections.spawn(async move {
                    let (read, write) = tokio::io::split(stream);
                    if let Err(err) = wire::serve(&*host, read, write).await {
                        eprintln!("verona serve: client disconnected: {err}");
                    }
                });
            }
            Some(result) = connections.join_next(), if !connections.is_empty() => {
                if let Err(err) = result {
                    eprintln!("verona serve: client task failed: {err}");
                }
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

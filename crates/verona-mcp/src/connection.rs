//! Connection ownership, handshake and catalogue invalidation (#206, #648).

mod transport;

use std::{process::Stdio, sync::Arc, time::Duration};

use rmcp::{
    ClientLifecycleMode, ClientServiceExt, Peer, RoleClient,
    model::{ProtocolVersion, SubscriptionFilter},
    service::RunningServiceCancellationToken,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use tokio::{sync::watch, task::JoinHandle};
use verona_tools::result::ToolError;

pub(super) use transport::request_failed;
use transport::{ClientTransport, Kind, startup_failed};

use crate::{
    Endpoint, Lifecycle, failed,
    legacy::{Handler, LegacyOptions},
};

impl From<Lifecycle> for ClientLifecycleMode {
    fn from(value: Lifecycle) -> Self {
        let preferred_versions = vec![ProtocolVersion::V_2026_07_28];
        match value {
            Lifecycle::Initialize => Self::Initialize,
            Lifecycle::Discover => Self::Discover { preferred_versions },
            Lifecycle::Auto => Self::Auto {
                preferred_versions,
                legacy_version: Some(ProtocolVersion::V_2025_11_25),
            },
        }
    }
}

pub(super) struct Connection {
    pub(super) peer: Peer<RoleClient>,
    pub(super) catalog: crate::catalog::Cache,
    cancel: Option<RunningServiceCancellationToken>,
    monitor: JoinHandle<()>,
}

impl Kind {
    fn new(
        endpoint: &Endpoint,
        child_env: &std::collections::BTreeMap<String, String>,
    ) -> Result<Self, ToolError> {
        Ok(match endpoint {
            Endpoint::Stdio {
                program,
                args,
                cwd,
                secrets,
            } => {
                // The server gets its own process tree, which is killed when
                // the transport drops the child, even after a graceful exit.
                let command = verona_exec::process::long_lived_command(
                    program,
                    |command| {
                        command.current_dir(cwd).args(args).envs(child_env);
                    },
                    secrets,
                );
                let (transport, _) = TokioChildProcess::builder(command)
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(failed)?;
                Self::Child(transport)
            }
            Endpoint::Http(url) => {
                if !matches!(url.scheme(), "https" | "http") {
                    return Err(ToolError::invalid_arguments(
                        "MCP HTTP endpoint requires an http or https URL",
                    ));
                }
                let transport = StreamableHttpClientTransport::with_client(
                    http_client()?,
                    StreamableHttpClientTransportConfig::with_uri(url.as_str()),
                );
                Self::Http(transport)
            }
            Endpoint::AuthorizedHttp(endpoint) => {
                let client = crate::authorization::Client::new(http_client()?, endpoint.clone());
                let transport = StreamableHttpClientTransport::with_client(
                    client,
                    StreamableHttpClientTransportConfig::with_uri(endpoint.url().as_str()),
                );
                Self::Authorized(transport)
            }
        })
    }
}

impl Connection {
    pub(super) async fn start(
        endpoint: &Endpoint,
        child_env: &std::collections::BTreeMap<String, String>,
        mode: Lifecycle,
        changes: watch::Sender<()>,
        legacy: Arc<LegacyOptions>,
        timeout: Duration,
    ) -> Result<Self, ToolError> {
        let handler = Handler::new(legacy, timeout);
        let transport = ClientTransport::new(Kind::new(endpoint, child_env)?, changes.clone());
        let service = handler
            .serve_with_lifecycle(transport, mode.into())
            .await
            .map_err(startup_failed)?;
        let peer = service.peer().clone();
        // The source caches a complete inventory with its original page
        // deadlines. SDK page reuse would restart those clocks and could
        // retain rejected resource or prompt payloads.
        peer.set_response_cache_config(rmcp::ClientCacheConfig::disabled())
            .await;
        let listen = peer.peer_info().is_some_and(|info| {
            info.protocol_version == ProtocolVersion::V_2026_07_28
                && info
                    .capabilities
                    .tools
                    .as_ref()
                    .and_then(|tools| tools.list_changed)
                    == Some(true)
        });
        let subscription = if listen {
            let subscription = peer
                .listen(SubscriptionFilter::builder().tools_list_changed().build())
                .await
                .map_err(request_failed)?;
            if subscription.acknowledged().tools_list_changed != Some(true) {
                return Err(ToolError::failed(
                    "MCP server declined catalogue change notifications",
                ));
            }
            Some(subscription)
        } else {
            None
        };
        let cancel = service.cancellation_token();
        let subscription_closed = service.cancellation_token();
        let monitor = tokio::spawn(async move {
            let notifications = async {
                if let Some(mut subscription) = subscription {
                    // The transport recorded each change as it read it.
                    // Drain the stream so its buffer never fills.
                    while let Ok(Some(_)) = subscription.next().await {}
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let waiting = service.waiting();
            tokio::pin!(waiting);
            tokio::select! {
                _ = &mut waiting => {}
                () = notifications => {
                    subscription_closed.cancel();
                    let _ = waiting.await;
                }
            }
            changes.send_replace(());
        });
        Ok(Self {
            peer,
            catalog: crate::catalog::Cache::default(),
            cancel: Some(cancel),
            monitor,
        })
    }

    pub(super) fn live(&self) -> bool {
        !self.monitor.is_finished() && !self.peer.is_transport_closed()
    }

    pub(super) async fn close(mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        if tokio::time::timeout(Duration::from_secs(5), &mut self.monitor)
            .await
            .is_err()
        {
            self.monitor.abort();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "#749 builds the Streamable HTTP client through HttpClient"
)]
fn http_client() -> Result<reqwest::Client, ToolError> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(failed)
}

//! Connection ownership, handshake and catalogue invalidation (#206, #648).

mod client;
mod transport;

use std::{collections::BTreeMap, process::Stdio, sync::Arc, time::Duration};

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
use verona_provider::http::{HttpClient, HttpConfig};
use verona_tools::result::ToolError;
use verona_types::EnvVarName;

use client::Client;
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
        child_env: &BTreeMap<EnvVarName, String>,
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
                Self::Child(Box::new(transport))
            }
            Endpoint::Http(url) => {
                let transport = StreamableHttpClientTransport::with_client(
                    Client::new(http_client()?.reqwest().clone()),
                    StreamableHttpClientTransportConfig::with_uri(url.as_str()),
                );
                Self::Http(transport)
            }
            Endpoint::AuthorizedHttp(endpoint) => {
                let client = crate::authorization::Client::new(
                    http_client()?.reqwest().clone(),
                    endpoint.clone(),
                );
                let transport = StreamableHttpClientTransport::with_client(
                    Client::new(client),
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
        child_env: &BTreeMap<EnvVarName, String>,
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
        #[expect(
            clippy::disallowed_methods,
            reason = "Connection holds the handle, and dropping it cancels the service, which ends the monitor"
        )]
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
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "this waits for the end of the service, whatever it was"
                    )]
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

/// The Streamable HTTP client: Verona's client policy (connect timeout, user
/// agent, proxy) with redirects off, so requests, and any bearer token, reach
/// only the approved endpoint URL.
///
/// The transport receives the bare reqwest client, so neither a total request
/// timeout nor `HttpConfig`'s first-byte and idle timeouts apply. A total
/// timeout would cut the long-lived SSE responses Streamable HTTP keeps open.
/// Instead the source's timeout bounds startup, each catalogue listing, each
/// resource request, a complete prompt listing and each prompt invocation. A
/// tool call has no source timeout: the host's execution deadline for that
/// tool (`SchedulerConfig::timeout` and `tool_timeouts` in `verona-core`), or
/// an interruption, cancels its context and drops the request.
fn http_client() -> Result<HttpClient, ToolError> {
    HttpClient::with_redirect_policy(HttpConfig::default(), reqwest::redirect::Policy::none())
        .map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamable_http_client_has_the_documented_connect_timeout() {
        // docs/configuration.md states this limit for Streamable HTTP servers.
        let client = http_client().unwrap();
        assert_eq!(client.config().connect_timeout, Duration::from_secs(10));
    }
}

//! MCP servers as host-controlled Verona tool sources (#206).
//!
//! Connect an approved endpoint with [`McpSource::connect`] and mount it using
//! [`verona_tools::registry::ToolRegistry::attach_source`] with an MCP origin.
//! The host chooses the namespace and trust. A later request can reconnect a
//! lost server. A tool call is never replayed on a new connection. A modern
//! server can pause the current call for input. Attach an
//! `Arc<dyn verona_tools_session::ask_user::QuestionHost>` as the tool
//! context's environment to offer interactive forms for that call.
//! Resource-capable servers also expose `verona_list_resources` and
//! `verona_read_resource` in their own tool namespace. User-selected prompts
//! are available separately through [`McpSource::list_prompts`].
//!
//! ```no_run
//! use std::{sync::Arc, time::Duration};
//! use verona_mcp::{Endpoint, Lifecycle, McpSource};
//! use verona_tools::{registry::{ToolOrigin, ToolRegistry}, source::SourceTrust};
//!
//! # async fn attach() -> Result<(), Box<dyn std::error::Error>> {
//! let endpoint = Endpoint::Http("http://127.0.0.1:8080/mcp".parse()?);
//! let source = Arc::new(McpSource::connect(endpoint, Lifecycle::Auto, Duration::from_secs(30)).await?);
//! let mut registry = ToolRegistry::new();
//! registry.attach_source(ToolOrigin::mcp("local"), SourceTrust::Untrusted, source.clone()).await?;
//! // The host can now dispatch the registry's qualified names.
//! source.shutdown().await;
//! # Ok(())
//! # }
//! ```

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod authorization;
pub mod catalog;
pub mod config;
mod connection;
mod elicitation;
pub mod legacy;
mod resources;

use std::{collections::BTreeMap, fmt, sync::Arc};
use std::{ffi::OsString, path::PathBuf, time::Duration};

use async_trait::async_trait;
use connection::Connection;
use rmcp::{
    Peer, RoleClient,
    model::{CallToolRequestParams, ContentBlock},
};
use serde_json::Value;
use tokio::sync::{Mutex, watch};
use verona_credentials::environment::SecretEnvironment;
use verona_tools::{
    context::ToolContext,
    result::{ToolContent, ToolError, ToolResult},
    source::{SourceListing, ToolSource},
    tool::ToolDefinition,
};
use verona_types::{EnvVarName, HttpEndpoint, MediaType, endpoint::McpServerUrl};

/// A host-approved MCP endpoint. Program arguments pass directly to the child.
#[derive(Clone)]
pub enum Endpoint {
    /// Spawn a server and communicate over its standard streams.
    Stdio {
        /// Program to launch.
        program: PathBuf,
        /// Individual arguments.
        args: Vec<OsString>,
        /// Working directory for every start, including restarts.
        cwd: PathBuf,
        /// Host credential environment variables to remove from the child.
        secrets: SecretEnvironment,
    },
    /// Connect to a Streamable HTTP server.
    Http(HttpEndpoint<McpServerUrl>),
    /// Connect to an approved OAuth-protected Streamable HTTP server.
    AuthorizedHttp(authorization::AuthorizedEndpoint),
}

// A derived implementation would also print stdio arguments and the path of
// a URL, which can hold a token.
impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio { program, .. } => f
                .debug_struct("Stdio")
                .field("program", program)
                .finish_non_exhaustive(),
            Self::AuthorizedHttp(endpoint) => fmt::Debug::fmt(endpoint, f),
            Self::Http(url) => f
                .debug_struct("Http")
                .field("origin", &url.as_url().origin().ascii_serialization())
                .finish_non_exhaustive(),
        }
    }
}

/// Handshake policy used on every connection.
#[derive(Clone, Copy, Debug, Default)]
pub enum Lifecycle {
    /// Negotiate a stateful 2025-era session.
    Initialize,
    /// Request the stateless 2026-07-28 lifecycle.
    Discover,
    /// Probe for discovery, then negotiate a stateful session if needed.
    #[default]
    Auto,
}

/// The server's local connection state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    /// A live MCP transport is attached.
    Connected,
    /// The transport closed. A fresh list or call can reconnect.
    Disconnected,
    /// The host explicitly shut the source down.
    Stopped,
}

struct State {
    changes: watch::Sender<()>,
    connection: Option<Connection>,
}

/// One restartable connection behind Verona's tool-source interface.
pub struct McpSource {
    endpoint: Endpoint,
    child_env: BTreeMap<EnvVarName, String>,
    mode: Lifecycle,
    timeout: Duration,
    legacy: Arc<legacy::LegacyOptions>,
    changes: watch::Receiver<()>,
    state: Mutex<Option<State>>,
}

impl fmt::Debug for McpSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpSource")
            .field("endpoint", &self.endpoint)
            .field("mode", &self.mode)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl McpSource {
    /// Start an approved server. The timeout bounds startup, each resource
    /// request, a complete prompt listing and each prompt invocation.
    ///
    /// # Errors
    /// Returns a transport, negotiation or timeout error if startup fails.
    pub async fn connect(
        endpoint: Endpoint,
        mode: Lifecycle,
        timeout: Duration,
    ) -> Result<Self, ToolError> {
        Self::with_environment(endpoint, mode, timeout, BTreeMap::new()).await
    }

    /// Start an approved server with explicit child environment variables.
    /// Stdio servers receive the overrides on every launch, before the host
    /// scrubs its reserved credential names. Remote endpoints ignore them.
    ///
    /// # Errors
    /// Returns a transport, negotiation or timeout error if startup fails.
    pub async fn with_environment(
        endpoint: Endpoint,
        mode: Lifecycle,
        timeout: Duration,
        child_env: BTreeMap<EnvVarName, String>,
    ) -> Result<Self, ToolError> {
        Self::open(
            endpoint,
            mode,
            timeout,
            child_env,
            legacy::LegacyOptions::default(),
        )
        .await
    }

    /// Connect an approved 2025-era server with explicit, per-server
    /// compatibility settings. Only this constructor can enable roots or
    /// sampling. Restarts preserve these grants until the source is shut down.
    ///
    /// # Errors
    /// Reports the same handshake and transport failures as [`Self::connect`].
    pub async fn connect_legacy(
        endpoint: Endpoint,
        timeout: Duration,
        options: legacy::LegacyOptions,
    ) -> Result<Self, ToolError> {
        Self::open(
            endpoint,
            Lifecycle::Initialize,
            timeout,
            BTreeMap::new(),
            options,
        )
        .await
    }

    async fn open(
        endpoint: Endpoint,
        mode: Lifecycle,
        timeout: Duration,
        child_env: BTreeMap<EnvVarName, String>,
        options: legacy::LegacyOptions,
    ) -> Result<Self, ToolError> {
        let (sender, changes) = watch::channel(());
        let source = Self {
            endpoint,
            child_env,
            mode,
            timeout,
            legacy: Arc::new(options),
            changes,
            state: Mutex::new(Some(State {
                changes: sender,
                connection: None,
            })),
        };
        source.peer().await?;
        Ok(source)
    }

    /// Inspect local health without starting a disconnected server.
    pub async fn health(&self) -> Health {
        match self.state.lock().await.as_ref() {
            None => Health::Stopped,
            Some(state) if state.connection.as_ref().is_some_and(Connection::live) => {
                Health::Connected
            }
            Some(_) => Health::Disconnected,
        }
    }

    /// Stop the current connection and negotiate a fresh one.
    ///
    /// # Errors
    /// Reports startup failures or a source already shut down by the host.
    pub async fn restart(&self) -> Result<(), ToolError> {
        let mut guard = self.state.lock().await;
        let state = guard.as_mut().ok_or_else(stopped)?;
        if let Some(previous) = state.connection.take() {
            previous.close().await;
        }
        self.start(state).await?;
        state.changes.send_replace(());
        Ok(())
    }

    /// Close the transport and its catalogue notification channel.
    pub async fn shutdown(&self) {
        let mut guard = self.state.lock().await;
        if let Some(mut state) = guard.take()
            && let Some(connection) = state.connection.take()
        {
            connection.close().await;
        }
    }

    async fn peer(&self) -> Result<Peer<RoleClient>, ToolError> {
        Ok(self.peer_with_cache().await?.0)
    }

    async fn peer_with_cache(&self) -> Result<(Peer<RoleClient>, catalog::Cache), ToolError> {
        let mut guard = self.state.lock().await;
        let state = guard.as_mut().ok_or_else(stopped)?;
        if !state.connection.as_ref().is_some_and(Connection::live) {
            if let Some(previous) = state.connection.take() {
                previous.close().await;
            }
            self.start(state).await?;
        }
        let connection = state.connection.as_ref().ok_or_else(stopped)?;
        Ok((connection.peer.clone(), connection.catalog.clone()))
    }

    async fn start(&self, state: &mut State) -> Result<(), ToolError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "a timeout's error says only that it passed, which Timeout says with its length"
        )]
        let connection = tokio::time::timeout(
            self.timeout,
            Connection::start(
                &self.endpoint,
                &self.child_env,
                self.mode,
                state.changes.clone(),
                Arc::clone(&self.legacy),
                self.timeout,
            ),
        )
        .await
        .map_err(|_| ToolError::timeout(self.timeout))??;
        state.connection = Some(connection);
        Ok(())
    }
}

fn stopped() -> ToolError {
    ToolError::failed("MCP source has been shut down")
}

fn failed(error: impl fmt::Display) -> ToolError {
    ToolError::failed(format!("MCP server: {error}"))
}

#[async_trait]
impl ToolSource for McpSource {
    async fn list(&self) -> Result<Vec<ToolDefinition>, ToolError> {
        Ok(self.list_with_snapshot().await?.tools)
    }

    async fn list_with_snapshot(&self) -> Result<SourceListing, ToolError> {
        self.listing(|_| true).await
    }

    async fn call(
        &self,
        name: &str,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let Value::Object(args) = args else {
            return Err(ToolError::invalid_arguments(
                "MCP tool arguments must be a JSON object",
            ));
        };
        let run = async {
            let peer = self.peer().await?;
            if resources::reserved(name) {
                #[expect(
                    clippy::map_err_ignore,
                    reason = "a timeout's error says only that it passed, which Timeout says with its length"
                )]
                return tokio::time::timeout(self.timeout, resources::call(&peer, ctx, name, args))
                    .await
                    .map_err(|_| ToolError::timeout(self.timeout))?;
            }
            let request = CallToolRequestParams::new(name.to_owned()).with_arguments(args);
            let _active = self.legacy.begin_call(name).await;
            let result = elicitation::call(&peer, ctx, request).await?;
            tool_result(result)
        };
        // Dropping the future cancels the current request or withdraws its form.
        tokio::select! {
            biased;
            () = ctx.cancellation().cancelled() => Err(ToolError::Cancelled),
            result = run => result.map(|mut result| {
                result.mcp_tool = Some(name.to_owned());
                result
            }),
        }
    }

    fn subscribe(&self) -> Option<watch::Receiver<()>> {
        let mut changes = self.changes.clone();
        changes.borrow_and_update();
        Some(changes)
    }
}

fn tool_result(result: rmcp::model::CallToolResult) -> Result<ToolResult, ToolError> {
    let mut output = ToolResult::new(
        result
            .content
            .into_iter()
            .map(|block| match block {
                ContentBlock::Text(text) => Ok(ToolContent::text(text.text)),
                ContentBlock::Image(image) => Ok(match MediaType::new(image.mime_type.as_str()) {
                    Ok(media_type) => ToolContent::image(media_type, image.data),
                    Err(_) => omitted_image(&image.mime_type),
                }),
                other => serde_json::to_string(&other)
                    .map(ToolContent::text)
                    .map_err(failed),
            })
            .collect::<Result<_, _>>()?,
    )
    .with_error(result.is_error.unwrap_or(false));
    output.structured = result.structured_content;
    Ok(output)
}

/// Stands in for an image whose `mimeType` does not validate, so the rest of
/// the result survives and no recorded image carries a type that matches
/// nothing. It names the media type and leaves out the data.
fn omitted_image(mime_type: &str) -> ToolContent {
    ToolContent::text(format!(
        "[Image omitted: {mime_type:?} is not a valid media type.]"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rmcp::model::CallToolResult;

    proptest! {
        #[test]
        fn content_order_error_and_structured_presence_survive_lowering(
            segments in prop::collection::vec((any::<bool>(), ".{0,32}"), 0..12),
            structured in prop::option::of(prop::option::of(".{0,24}")),
            is_error in any::<bool>()
        ) {
            let mut wire = Vec::new();
            let mut expected = Vec::new();
            for (image, data) in segments {
                if image {
                    wire.push(ContentBlock::image(data.clone(), "image/png"));
                    expected.push(ToolContent::image(MediaType::IMAGE_PNG, data));
                } else {
                    wire.push(ContentBlock::text(data.clone()));
                    expected.push(ToolContent::text(data));
                }
            }
            let mut result = CallToolResult::success(wire);
            result.is_error = Some(is_error);
            let structured = structured.map(|value| value.map_or(Value::Null, Value::String));
            result.structured_content.clone_from(&structured);
            let lower = tool_result(result).unwrap();
            prop_assert_eq!(lower.content, expected);
            prop_assert_eq!(lower.structured, structured);
            prop_assert_eq!(lower.is_error, is_error);
        }
    }

    #[test]
    fn an_image_keeps_a_valid_media_type_as_the_server_wrote_it() {
        let result =
            CallToolResult::success(vec![ContentBlock::image("iVBORw0KGgo=", "image/PNG")]);
        let lowered = tool_result(result).unwrap();
        let [ToolContent::Image { media_type, data }] = lowered.content.as_slice() else {
            panic!("expected one image: {:?}", lowered.content);
        };
        assert_eq!(media_type.as_str(), "image/PNG");
        assert!(media_type.is(&MediaType::IMAGE_PNG));
        assert_eq!(data, "iVBORw0KGgo=");
    }

    #[test]
    fn an_image_with_an_invalid_media_type_becomes_a_notice() {
        let result = CallToolResult::success(vec![
            ContentBlock::text("before"),
            ContentBlock::image("iVBORw0KGgo=", "png"),
            ContentBlock::text("after"),
        ]);
        let lowered = tool_result(result).unwrap();
        assert_eq!(
            lowered.content,
            [
                ToolContent::text("before"),
                ToolContent::text(r#"[Image omitted: "png" is not a valid media type.]"#),
                ToolContent::text("after"),
            ]
        );
        assert!(!lowered.is_error);
    }
}

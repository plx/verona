//! Optional compatibility callbacks for approved, stateful MCP servers (#235).
//!
//! Pass [`LegacyOptions`] to [`crate::McpSource::connect_legacy`]. Ordinary
//! connections advertise neither feature. These grants come from the host,
//! never from a repository, server declaration or model request.
//!
//! ```no_run
//! use std::{num::NonZeroU32, path::Path, sync::Arc, time::Duration};
//! use verona_mcp::{Endpoint, McpSource, legacy::{LegacyOptions, Sampler}};
//! use verona_roles::resolve::Resolution;
//!
//! # async fn connect(endpoint: Endpoint, approved: &Path, role: Resolution, host: Arc<dyn Sampler>)
//! # -> Result<(), Box<dyn std::error::Error>> {
//! let options = LegacyOptions::default()
//!     .with_root(approved)?
//!     .with_sampling(role, NonZeroU32::new(256).expect("nonzero budget"), host);
//! let source = McpSource::connect_legacy(endpoint, Duration::from_secs(30), options).await?;
//! // Mount the source in the registry with SourceTrust::Untrusted.
//! source.shutdown().await;
//! # Ok(())
//! # }
//! ```
#![expect(
    deprecated,
    reason = "Only this adapter speaks the deprecated MCP client methods"
)]

use std::{
    fmt,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use rmcp::{
    ClientHandler, RoleClient,
    model::{
        ClientConfig, ContextInclusion, CreateMessageRequestMethod, CreateMessageRequestParams,
        CreateMessageResult, ErrorCode, ErrorData, Implementation, ListRootsRequestMethod,
        ListRootsResult, ProtocolVersion, Role, Root, RootsCapabilities, SamplingCapability,
        SamplingMessage, SamplingMessageContentBlock,
    },
    service::RequestContext,
};
use tokio::sync::{Mutex, MutexGuard, watch};
use url::Url;
use verona_roles::resolve::Resolution;
use verona_tools::result::ToolError;

/// An untrusted message from the server, with its text blocks in wire order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// The server supplied a user turn.
    User(Vec<String>),
    /// The server supplied an assistant turn.
    Assistant(Vec<String>),
}

/// The server's request, restricted to text and the host's output budget.
/// All text, including the suggested system prompt, is untrusted.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    /// The server-local tool currently being called.
    pub tool: String,
    /// Suggested instructions, subject to host review.
    pub system_prompt: Option<String>,
    /// Conversation turns supplied by this server alone.
    pub messages: Vec<Message>,
    /// The smaller of the host and server limits.
    pub max_tokens: NonZeroU32,
    /// Suggested stop sequences.
    pub stop_sequences: Vec<String>,
    /// Suggested temperature.
    pub temperature: Option<f32>,
}

/// Host policy and execution for one resolved Verona role.
///
/// Review the request, enforce the role's budget and record any invocation
/// through the host's usual role runner. Return only approved reply text.
/// Return `None` on denial or failure. Do not include ambient session context,
/// credentials or tools. Cancellation drops the future.
#[async_trait]
pub trait Sampler: Send + Sync {
    /// Request and approve a text completion using this exact resolution.
    async fn sample(&self, role: &Resolution, request: Sample) -> Option<String>;
}

struct Sampling {
    role: Resolution,
    limit: NonZeroU32,
    host: Arc<dyn Sampler>,
    calls: Mutex<()>,
    active: watch::Sender<Option<String>>,
    in_flight: Mutex<()>,
}

/// Per-server grants. Both callbacks are disabled by default.
#[derive(Default)]
pub struct LegacyOptions {
    roots: Vec<PathBuf>,
    sampling: Option<Sampling>,
}

impl fmt::Debug for LegacyOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LegacyOptions")
            .field("roots", &self.roots.len())
            .field("sampling", &self.sampling.is_some())
            .finish()
    }
}

impl LegacyOptions {
    /// Publish the canonical file URI of an approved, accessible directory.
    /// Repeat to add more directories. No directory is inferred from a server's
    /// working directory. Sharing a root does not grant filesystem permissions.
    ///
    /// # Errors
    /// Rejects relative paths and inaccessible directories.
    pub fn with_root(mut self, directory: impl AsRef<Path>) -> Result<Self, ToolError> {
        let path = directory.as_ref();
        if !path.is_absolute() {
            return Err(ToolError::invalid_arguments("MCP roots must be absolute"));
        }
        let root = path.canonicalize().map_err(|error| inaccessible(&error))?;
        std::fs::read_dir(&root).map_err(|error| inaccessible(&error))?;
        if !self.roots.contains(&root) {
            self.roots.push(root);
        }
        Ok(self)
    }

    /// Permit text-only sampling during a tool call. The host resolves the
    /// role before connecting and reviews every request. Calls on this source
    /// serialize so a legacy callback has one unambiguous parent.
    #[must_use]
    pub fn with_sampling(
        mut self,
        role: Resolution,
        limit: NonZeroU32,
        host: Arc<dyn Sampler>,
    ) -> Self {
        self.sampling = Some(Sampling {
            role,
            limit,
            host,
            calls: Mutex::new(()),
            active: watch::Sender::new(None),
            in_flight: Mutex::new(()),
        });
        self
    }

    pub(super) async fn begin_call(&self, tool: &str) -> Option<Active<'_>> {
        let sampling = self.sampling.as_ref()?;
        let guard = sampling.calls.lock().await;
        sampling.active.send_replace(Some(tool.to_owned()));
        Some(Active {
            sampling,
            _guard: guard,
        })
    }
}

/// The system's error holds no path.
fn inaccessible(error: &std::io::Error) -> ToolError {
    ToolError::invalid_arguments(format!("MCP root is not an accessible directory: {error}"))
}

pub(super) struct Active<'a> {
    sampling: &'a Sampling,
    _guard: MutexGuard<'a, ()>,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.sampling.active.send_replace(None);
    }
}

pub(super) struct Handler {
    options: Arc<LegacyOptions>,
    timeout: Duration,
}

impl Handler {
    pub(super) fn new(options: Arc<LegacyOptions>, timeout: Duration) -> Self {
        if let Some(sampling) = &options.sampling {
            sampling.active.send_replace(None);
        }
        Self { options, timeout }
    }
}

fn stateful(context: &RequestContext<RoleClient>) -> bool {
    context
        .peer
        .peer_info()
        .is_some_and(|info| info.protocol_version <= ProtocolVersion::LATEST_WITH_INITIALIZE)
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.client_info = Implementation::new("verona", env!("CARGO_PKG_VERSION"));
        if !self.options.roots.is_empty() {
            info.capabilities.roots = Some(RootsCapabilities::default());
        }
        if self.options.sampling.is_some() {
            info.capabilities.sampling = Some(SamplingCapability::default());
        }
        if info.capabilities.roots.is_some() || info.capabilities.sampling.is_some() {
            info.protocol_version = ProtocolVersion::LATEST_WITH_INITIALIZE;
        }
        info
    }

    async fn list_roots(
        &self,
        context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        if self.options.roots.is_empty() || !stateful(&context) {
            return Err(ErrorData::method_not_found::<ListRootsRequestMethod>());
        }
        let mut roots = Vec::new();
        for path in &self.options.roots {
            // Never follow a replacement symlink to a newly visible directory.
            // absent-ok: a root that does not resolve is not offered either.
            if tokio::fs::canonicalize(path).await.as_ref().ok() == Some(path)
                && tokio::fs::read_dir(path).await.is_ok()
                && let Ok(uri) = Url::from_directory_path(path)
            {
                roots.push(Root::new(uri));
            }
        }
        Ok(ListRootsResult::new(roots))
    }

    async fn create_message(
        &self,
        params: CreateMessageRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, ErrorData> {
        let Some(sampling) = self
            .options
            .sampling
            .as_ref()
            .filter(|_| stateful(&context))
        else {
            return Err(ErrorData::method_not_found::<CreateMessageRequestMethod>());
        };
        let denied = || ErrorData::new(ErrorCode(-1), "Sampling declined", None);
        let mut active = sampling.active.subscribe();
        let tool = active.borrow_and_update().clone().ok_or_else(denied)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the lock fails only while another sample runs, and the server learns only that this one is declined"
        )]
        let _guard = sampling.in_flight.try_lock().map_err(|_| denied())?;
        let sample = checked_request(params, tool, sampling.limit)?;
        let request = sampling.host.sample(&sampling.role, sample);
        let reply = tokio::select! {
            biased;
            () = context.ct.cancelled() => return Err(denied()),
            _ = active.changed() => return Err(denied()),
            result = tokio::time::timeout(self.timeout, request) => result.ok().flatten().ok_or_else(denied)?,
        };
        Ok(CreateMessageResult::new(
            SamplingMessage::new(Role::Assistant, SamplingMessageContentBlock::text(reply)),
            sampling.role.model.to_string(),
        ))
    }
}

fn checked_request(
    params: CreateMessageRequestParams,
    tool: String,
    limit: NonZeroU32,
) -> Result<Sample, ErrorData> {
    let invalid = || ErrorData::invalid_params("Expected a text-only sampling request", None);
    if params.tools.is_some()
        || params.tool_choice.is_some()
        || !matches!(params.include_context, None | Some(ContextInclusion::None))
        || params.messages.is_empty()
    {
        return Err(invalid());
    }
    let max_tokens = NonZeroU32::new(params.max_tokens)
        .ok_or_else(invalid)?
        .min(limit);
    let mut messages = Vec::with_capacity(params.messages.len());
    for message in params.messages {
        if message.content.is_empty() {
            return Err(invalid());
        }
        let mut blocks = Vec::new();
        for block in message.content.into_vec() {
            let SamplingMessageContentBlock::Text(text) = block else {
                return Err(invalid());
            };
            blocks.push(text.text);
        }
        messages.push(match message.role {
            Role::User => Message::User(blocks),
            Role::Assistant => Message::Assistant(blocks),
        });
    }
    Ok(Sample {
        tool,
        system_prompt: params.system_prompt,
        messages,
        max_tokens,
        stop_sequences: params.stop_sequences.unwrap_or_default(),
        temperature: params.temperature,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn a_request_respects_both_output_limits_and_preserves_roles(
            offered in 1..=u32::MAX,
            configured in 1..=u32::MAX,
            turns in prop::collection::vec((any::<bool>(), ".{0,32}"), 1..12),
        ) {
            let messages = turns.iter().map(|(user,text)| SamplingMessage::new(
                if *user {Role::User} else {Role::Assistant},
                SamplingMessageContentBlock::text(text.clone()),
            )).collect();
            let params = CreateMessageRequestParams::new(messages,offered);
            let request = checked_request(params, "test".into(), NonZeroU32::new(configured).unwrap()).unwrap();
            prop_assert_eq!(request.max_tokens.get(),offered.min(configured));
            let expected:Vec<_> = turns.into_iter().map(|(user,text)| if user {
                Message::User(vec![text])
            }else{
                Message::Assistant(vec![text])
            }).collect();
            prop_assert_eq!(request.messages, expected);
        }
    }
}

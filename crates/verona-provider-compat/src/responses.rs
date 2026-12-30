//! Open Responses over HTTP/SSE (#221) and opt-in sequential turns (#586).
//!
//! Use a separate provider ID for each deployment. It namespaces model
//! options, rate limits, raw events and provider-bound replay.
//! Optional features belong to the exact deployed model. A model ID
//! resembling an OpenAI model never opts a server into OpenAI extensions.
//!
//! ```
//! use verona_provider::adapter::ProviderAdapter;
//! use verona_provider::request::CanonicalRequest;
//! use verona_provider_compat::responses::{Feature, OpenResponsesClient};
//! let client = OpenResponsesClient::new("local", "http://127.0.0.1:8080/v1")?
//!     .with_model("my-model", [Feature::Images]);
//! let request = CanonicalRequest::new("my-model");
//! assert!(client.capabilities(&request.model).images);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod chain;
mod compact;
mod prepare;

pub use chain::{Conversation, Turn};
pub use compact::{CompactRequest, Compaction};

use std::collections::BTreeMap;

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use verona_content::{
    block::{ContentBlock, MediaSource},
    item::Role,
};
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
        WireDialect,
    },
    error::LowerError,
    http::{HttpClient, HttpConfig},
    request::{CanonicalRequest, ToolSpec},
};
use verona_provider_openai::{
    client::{ClientError, ResponsesTransport},
    lower,
};
use verona_types::{
    AdapterId, ModelId, OPENAI_ADAPTER, ReasoningEffort,
    endpoint::{ApiRoot, IntoEndpoint},
};

/// Deployment setup errors. No model is contacted during setup.
#[derive(Debug, Error)]
pub enum OpenResponsesError {
    /// Provide a separate, nonempty deployment name.
    #[error("invalid or reserved Open Responses provider name")]
    Provider,
    /// The deployment did not opt this exact model into either stateful API.
    #[error("no configured conversation capabilities for this model")]
    Model,
    /// The HTTP pool or API base URL was invalid.
    #[error(transparent)]
    Transport(#[from] ClientError),
}

/// Optional functionality verified by the host for an exact model ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    /// Accept input images, including images in tool results.
    Images,
    /// Accept input files.
    Documents,
    /// Accept reasoning controls and stateless encrypted reasoning.
    Reasoning,
    /// Accept an explicit request for multiple tool calls in one response.
    ParallelTools,
    /// Create sequential responses on one connection with `store: false`.
    WebSocket,
    /// Accept standalone POSTs to the Responses compaction endpoint.
    Compaction,
}

#[derive(Clone, Copy, Debug, Default)]
struct Profile {
    caps: Capabilities,
    websocket: bool,
    compact: bool,
}

/// The portable Responses profile. Unlisted models support text and
/// function tools by default. The ordinary [`ProviderAdapter`] implementation
/// always uses full-history SSE. For explicit sequential calls, use
/// [`Self::conversation`] with a verified deployment and model.
#[derive(Clone, Debug)]
pub struct OpenResponsesClient {
    transport: ResponsesTransport,
    http: HttpClient,
    models: BTreeMap<ModelId, Profile>,
}

impl OpenResponsesClient {
    /// Append `responses` to an API root such as `https://example.org/v1`.
    ///
    /// # Errors
    /// Rejects invalid provider names, roots and HTTP configuration.
    pub fn new(
        provider: impl Into<AdapterId>,
        base_url: impl IntoEndpoint<ApiRoot>,
    ) -> Result<Self, OpenResponsesError> {
        let http = HttpClient::new(HttpConfig::default()).map_err(ClientError::Http)?;
        Self::with_http(provider, base_url, http)
    }

    /// Use the host's shared HTTP client, including its connection and rate limits.
    ///
    /// # Errors
    /// Rejects invalid provider names, the built-in OpenAI identity, and
    /// invalid roots, including embedded credentials, queries or fragments.
    pub fn with_http(
        provider: impl Into<AdapterId>,
        base_url: impl IntoEndpoint<ApiRoot>,
        http: HttpClient,
    ) -> Result<Self, OpenResponsesError> {
        let provider = provider.into();
        if provider.as_str().is_empty()
            || provider
                .as_str()
                .eq_ignore_ascii_case(OPENAI_ADAPTER.as_str())
            || !provider
                .as_str()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(OpenResponsesError::Provider);
        }
        let adapter = AdapterInfo::new(provider, "open-responses-v3");
        Ok(Self {
            transport: ResponsesTransport::new(http.clone(), base_url, adapter)?,
            http,
            models: BTreeMap::new(),
        })
    }

    /// Set the complete list of optional features for one case-sensitive model ID.
    #[must_use]
    pub fn with_model(
        mut self,
        id: impl Into<ModelId>,
        features: impl IntoIterator<Item = Feature>,
    ) -> Self {
        let mut profile = Profile::default();
        let caps = &mut profile.caps;
        for feature in features {
            match feature {
                Feature::Images => caps.images = true,
                Feature::Documents => caps.documents = true,
                Feature::Reasoning => caps.reasoning = true,
                Feature::ParallelTools => caps.parallel_tool_calls = true,
                Feature::WebSocket => profile.websocket = true,
                Feature::Compaction => profile.compact = true,
            }
        }
        self.models.insert(id.into(), profile);
        self
    }
}

impl ProviderAdapter for OpenResponsesClient {
    fn info(&self) -> AdapterInfo {
        self.transport.info().clone()
    }

    fn deployment_scope(&self) -> Option<Vec<&[u8]>> {
        Some(self.transport.deployment_scope())
    }

    fn capabilities(&self, model: &ModelId) -> Capabilities {
        self.models.get(model).copied().unwrap_or_default().caps
    }

    fn dialect(&self, _model: &ModelId) -> WireDialect {
        WireDialect::Responses
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        let caps = self.capabilities(&request.model);
        if matches!(
            request.reasoning.as_ref().and_then(|r| r.effort),
            Some(ReasoningEffort::Minimal | ReasoningEffort::Max)
        ) {
            return Err(unsupported("reasoning.effort"));
        }
        if request.parallel_tool_calls == Some(true) && !caps.parallel_tool_calls {
            return Err(unsupported("parallel_tool_calls"));
        }
        if request
            .extras
            .get(&WireDialect::Responses.extras_key(&self.transport.info().id))
            .is_some_and(|fields| fields.contains_key("prompt_cache_retention"))
        {
            return Err(unsupported("prompt_cache_retention"));
        }
        for tool in &request.preamble.tools {
            let ToolSpec::Function { name, .. } = &tool.spec else {
                return Err(unsupported("native tool definition"));
            };
            check_name(name)?;
        }
        for item in &request.items {
            for block in &item.item.content {
                match block {
                    ContentBlock::ToolCall(call) => {
                        if call.toolset.is_some()
                            || call.id.as_str().is_empty()
                            || call.id.as_str().chars().count() > 64
                        {
                            return Err(unsupported("function namespace or call identifier"));
                        }
                        check_name(call.name.as_str())?;
                    }
                    ContentBlock::ToolResult(result) => {
                        for part in &result.content {
                            check_media(part, Role::User, caps)?;
                        }
                    }
                    part => check_media(part, item.item.role, caps)?,
                }
            }
        }
        Ok(lower::lower_for(request, self.info(), caps.reasoning)?)
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        self.transport.stream(&request, credentials, cancel)
    }
}

fn check_media(block: &ContentBlock, role: Role, caps: Capabilities) -> Result<(), LowerError> {
    let source = match block {
        ContentBlock::Image(_) if !caps.images => return Err(unsupported("input_image")),
        ContentBlock::Document(_) if !caps.documents => return Err(unsupported("input_file")),
        ContentBlock::Image(image) => &image.source,
        ContentBlock::Document(document) => &document.source,
        _ => return Ok(()),
    };
    // Only user messages and function outputs accept media. The shared
    // contract has URLs and inline data but no provider file identifiers.
    if role != Role::User || matches!(source, MediaSource::File { .. }) {
        return Err(unsupported("media role or file_id"));
    }
    Ok(())
}

fn check_name(name: &str) -> Result<(), LowerError> {
    if !(1..=64).contains(&name.len())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(unsupported("invalid function name"));
    }
    Ok(())
}

fn unsupported(what: &str) -> LowerError {
    LowerError::Unsupported { what: what.into() }
}

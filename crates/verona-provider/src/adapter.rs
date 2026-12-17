//! The interface every provider adapter implements.
//!
//! Owned by #51: Define canonical content blocks and the provider interface.
//!
//! An adapter does two things:
//!
//! 1. [`lower`](ProviderAdapter::lower) a [`CanonicalRequest`] into a
//!    [`LoweredRequest`]: the exact body bytes it will send, a [`SourceMap`]
//!    from parts of the body back to the request's [`SourceRef`]s, and a
//!    record of every material change it made on the way ([`Transformation`]),
//!    such as truncation or provider-bound content it did not replay. Lowering
//!    does no I/O.
//! 2. [`stream`](ProviderAdapter::stream) a lowered request to the provider
//!    and decode the response into [`ProviderEvent`]s.
//!
//! A lowered request is only *prepared*. Nothing in it says a model received
//! it; the first [`ProviderEvent::ResponseStart`] from `stream` is that
//! evidence (spec section 13.1).
//!
//! # Example
//!
//! A trivial in-memory adapter that echoes the last item's text:
//!
//! ```
//! use futures::{StreamExt, stream};
//! use serde_json::json;
//! use verona_content::block::ContentBlock;
//! use verona_content::item::{Item, Role};
//! use verona_provider::adapter::{
//!     AdapterInfo, CancelToken, Capabilities, Credentials, LoweredRequest, ProviderAdapter,
//!     ProviderStream, SourceMap, WireDialect,
//! };
//! use verona_provider::error::LowerError;
//! use verona_provider::event::{Delta, ProviderEvent, ResponseAccumulator, StopReason};
//! use verona_provider::request::{CanonicalRequest, RequestItem, SystemBlock};
//! use verona_types::ModelId;
//!
//! #[derive(Debug)]
//! struct Echo;
//!
//! impl ProviderAdapter for Echo {
//!     fn info(&self) -> AdapterInfo {
//!         AdapterInfo::new("echo", "1")
//!     }
//!
//!     fn capabilities(&self, _model: &ModelId) -> Capabilities {
//!         Capabilities::default()
//!     }
//!
//!     // Echo has no wire format of its own. It follows the Messages
//!     // conversation rules.
//!     fn dialect(&self, _model: &ModelId) -> WireDialect {
//!         WireDialect::Messages
//!     }
//!
//!     fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
//!         request.validate()?;
//!         let mut source_map = SourceMap::new();
//!         let mut messages = Vec::new();
//!         for item in &request.items {
//!             let text: String = item
//!                 .item
//!                 .content
//!                 .iter()
//!                 .filter_map(|block| match block {
//!                     ContentBlock::Text(text) => Some(text.text.as_str()),
//!                     _ => None,
//!                 })
//!                 .collect();
//!             source_map.push(format!("/messages/{}", messages.len()), item.source.clone(), None);
//!             messages.push(json!({"role": item.item.role, "text": text}));
//!         }
//!         let body = json!({"model": request.model, "messages": messages});
//!         let body = serde_json::to_vec(&body)
//!             .map_err(|error| LowerError::Encode { message: error.to_string() })?;
//!         Ok(LoweredRequest::new(self.info(), request.model.clone(), body, source_map))
//!     }
//!
//!     fn stream(
//!         &self,
//!         request: LoweredRequest,
//!         _credentials: Credentials,
//!         _cancel: CancelToken,
//!     ) -> ProviderStream {
//!         let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
//!         let text = body["messages"][0]["text"].as_str().unwrap_or_default().to_owned();
//!         let events = [
//!             ProviderEvent::ResponseStart { response_id: Some("r1".into()), model: None },
//!             ProviderEvent::BlockStart { index: 0, block: ContentBlock::text("") },
//!             ProviderEvent::BlockDelta { index: 0, delta: Delta::Text { text } },
//!             ProviderEvent::BlockStop { index: 0 },
//!             ProviderEvent::Stop { reason: StopReason::EndTurn },
//!         ];
//!         stream::iter(events.map(Ok)).boxed()
//!     }
//! }
//!
//! // Build a request.
//! let mut request = CanonicalRequest::new("echo-1");
//! request.preamble.system.push(SystemBlock::new("system-1", "Repeat after me."));
//! request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hello")));
//!
//! // Lower it, and check the source map resolves into the body.
//! let adapter = Echo;
//! let lowered = adapter.lower(&request)?;
//! let body: serde_json::Value = serde_json::from_slice(&lowered.body)?;
//! let mapping = lowered.source_map.resolve("/messages/0").expect("mapped");
//! assert_eq!(mapping.source.as_str(), "entry-1");
//! assert_eq!(body.pointer(&mapping.pointer).expect("in body")["text"], "Hello");
//! // The adapter neither sent the system block nor recorded dropping it.
//! assert_eq!(lowered.unaccounted_sources(&request), ["system-1"]);
//!
//! // Stream it and rebuild the response.
//! let events = adapter.stream(lowered, Credentials::None, CancelToken::new());
//! let events: Vec<_> = futures::executor::block_on(events.collect());
//! let mut accumulator = ResponseAccumulator::new();
//! for event in events {
//!     accumulator.apply(&event?)?;
//! }
//! let response = accumulator.finish();
//! assert!(response.is_complete());
//! assert_eq!(response.blocks, [ContentBlock::text("Hello")]);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use verona_types::ModelId;

use crate::error::{LowerError, ProviderError};
use crate::event::ProviderEvent;
use crate::request::{CanonicalRequest, SourceRef};

/// The stream [`ProviderAdapter::stream`] returns.
pub type ProviderStream = BoxStream<'static, Result<ProviderEvent, ProviderError>>;

/// A provider adapter: lowers canonical requests and streams responses.
///
/// Implementations are shared across tasks, so they hold their HTTP client
/// and configuration behind cheap clones and take everything else per call.
pub trait ProviderAdapter: Send + Sync + fmt::Debug {
    /// Which adapter this is, recorded with every invocation it prepares.
    fn info(&self) -> AdapterInfo;

    /// Identifies the deployment and any account selectors independently of
    /// credentials. These bytes enter only a session-scoped registration
    /// fingerprint. An adapter without stable deployment identity keeps
    /// cooldowns local to its live registration.
    fn deployment_scope(&self) -> Option<Vec<&[u8]>> {
        None
    }

    /// What `model` supports through this adapter.
    fn capabilities(&self, model: &ModelId) -> Capabilities;

    /// The wire format this adapter speaks for `model`.
    ///
    /// Most adapters speak one dialect for every model. An adapter that
    /// serves several publishers, such as Vertex AI, answers per model.
    /// Callers use the dialect, never [`AdapterInfo::id`], to decide which
    /// request extras the adapter reads and which conversation rules apply.
    fn dialect(&self, model: &ModelId) -> WireDialect;

    /// Turn `request` into the exact request this adapter would send.
    ///
    /// Lowering is deterministic and does no I/O. It validates the request
    /// ([`CanonicalRequest::validate`] plus the provider's own rules), omits
    /// provider-bound blocks it may not replay, maps every part of the body
    /// it produced back to a [`SourceRef`], and records every material change
    /// in [`LoweredRequest::transformations`]. It never truncates or drops
    /// content silently.
    ///
    /// # Errors
    ///
    /// When no valid request can be produced. That is a preparation failure:
    /// nothing was sent.
    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError>;

    /// Send `request` and decode the response.
    ///
    /// The stream follows the contract in [`crate::event`]. In addition:
    ///
    /// - It ends after its first error.
    /// - A failure before any event yields that error alone. A failure after
    ///   events have been yielded yields [`ProviderError::StreamInterrupted`]
    ///   carrying everything decoded so far.
    /// - When `cancel` fires, it stops reading and yields
    ///   [`ProviderError::Cancelled`] (inside `StreamInterrupted` if events
    ///   were already yielded).
    /// - It never retries on its own. Retry policy belongs to the caller.
    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancelToken,
    ) -> ProviderStream;
}

/// Identifies the adapter that prepared a request (spec section 13.1).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AdapterInfo {
    /// The adapter id: a stable name for this adapter instance, such as
    /// `"anthropic"`, `"bedrock"` or `"azure.<resource>.<deployment>"`. It
    /// names the instance, not the wire format it speaks; for that, see
    /// [`ProviderAdapter::dialect`]. It is not always the registration key
    /// the adapter is registered under, as for the Bedrock, Vertex, Azure
    /// and compatible transports.
    pub id: String,
    /// The adapter's version. A different version may lower the same request
    /// differently.
    pub version: String,
}

impl AdapterInfo {
    /// Adapter information.
    #[must_use]
    pub fn new(id: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            version: version.into(),
        }
    }
}

/// The wire format an adapter speaks for one model.
///
/// Several adapters share a format: Bedrock and Vertex AI serve Claude over
/// Anthropic Messages, and Azure OpenAI and Open Responses servers speak
/// OpenAI Responses. Code that depends on the format asks
/// [`ProviderAdapter::dialect`] rather than comparing adapter ids. The enum is
/// deliberately closed, so every match on it names every dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WireDialect {
    /// Anthropic Messages, directly or through Bedrock or Vertex AI.
    Messages,
    /// OpenAI Responses, directly or through Azure OpenAI or an Open
    /// Responses server.
    Responses,
    /// OpenAI-compatible Chat Completions.
    ChatCompletions,
    /// Google Gemini `GenerateContent`, directly or through Vertex AI.
    Gemini,
}

impl WireDialect {
    /// The [`CanonicalRequest::extras`] key that an adapter with id
    /// `adapter_id` reads when it speaks this dialect.
    ///
    /// Every Messages adapter lowers through the Anthropic lowerer, which
    /// reads `"anthropic"` whatever the adapter's id. Every other dialect
    /// reads the entry under the adapter's own id.
    ///
    /// ```
    /// use verona_provider::adapter::WireDialect;
    ///
    /// assert_eq!(WireDialect::Messages.extras_key("bedrock"), "anthropic");
    /// assert_eq!(WireDialect::Responses.extras_key("azure.r.d"), "azure.r.d");
    /// assert_eq!(WireDialect::ChatCompletions.extras_key("lab"), "lab");
    /// ```
    #[must_use]
    pub const fn extras_key(self, adapter_id: &str) -> &str {
        match self {
            Self::Messages => "anthropic",
            Self::Responses | Self::ChatCompletions | Self::Gemini => adapter_id,
        }
    }
}

/// Known request-wide limits on native media supplied by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MediaLimits {
    /// Maximum number of native images.
    pub images: usize,
    /// Maximum total pages in inline PDFs.
    pub pdf_pages: usize,
    /// Maximum aggregate size of encoded inline media.
    pub inline_bytes: usize,
}

/// What a model supports through an adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a capability descriptor is a set of independent flags"
)]
pub struct Capabilities {
    /// Whether cache breakpoints have any effect.
    pub prompt_caching: bool,
    /// The most cache breakpoints one request may carry, if limited.
    pub max_cache_breakpoints: Option<u32>,
    /// Whether reasoning controls have any effect.
    pub reasoning: bool,
    /// Whether image blocks are accepted as input.
    pub images: bool,
    /// Whether document blocks are accepted as input.
    pub documents: bool,
    /// Aggregate limits used to choose which retained tool results can still be sent natively.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_limits: Option<MediaLimits>,
    /// Whether the model can call several tools in one turn.
    pub parallel_tool_calls: bool,
}

/// A request prepared for one provider, exactly as it would be sent.
///
/// It is only prepared. Holding one says nothing about whether a model
/// received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoweredRequest {
    /// The adapter that prepared it.
    pub adapter: AdapterInfo,
    /// The model it is for.
    pub model: ModelId,
    /// Headers that are part of the request's meaning, such as an API version
    /// or beta flags. Credentials never go here; the adapter adds them from
    /// [`Credentials`] when it sends the request.
    pub headers: Vec<(String, String)>,
    /// The body, byte for byte as it will be sent.
    pub body: Bytes,
    /// Where each part of the body came from.
    pub source_map: SourceMap,
    /// Every material change made while lowering, in request order.
    pub transformations: Vec<Transformation>,
}

impl LoweredRequest {
    /// Borrows the complete provider input for a whole-request token count.
    #[must_use]
    pub fn as_count_request(&self) -> verona_tokens::endpoint::LoweredCountRequest<'_> {
        verona_tokens::endpoint::LoweredCountRequest {
            adapter: &self.adapter.id,
            headers: &self.headers,
            body: &self.body,
        }
    }

    /// A lowered request with no extra headers and no transformations.
    #[must_use]
    pub fn new(
        adapter: AdapterInfo,
        model: ModelId,
        body: impl Into<Bytes>,
        source_map: SourceMap,
    ) -> Self {
        Self {
            adapter,
            model,
            headers: Vec::new(),
            body: body.into(),
            source_map,
            transformations: Vec::new(),
        }
    }

    /// Source references in `request` that are neither mapped into the body
    /// nor named by a transformation, in request order.
    ///
    /// An adapter that accounts for everything returns an empty list. This is
    /// meant for adapter tests: a non-empty result means content went missing
    /// without a record.
    #[must_use]
    pub fn unaccounted_sources<'a>(&self, request: &'a CanonicalRequest) -> Vec<&'a SourceRef> {
        let accounted: BTreeSet<&SourceRef> = self
            .source_map
            .mappings()
            .iter()
            .map(|mapping| &mapping.source)
            .chain(self.transformations.iter().map(|change| &change.source))
            .collect();
        request
            .sources()
            .filter(|source| !accounted.contains(source))
            .collect()
    }
}

/// Maps parts of a lowered body back to the request elements they came from.
///
/// Each mapping names a location in the body by JSON Pointer (RFC 6901), such
/// as `/messages/3/content/1`, and the [`SourceRef`] (and block, when the
/// mapping is for one block of an item) it came from. An element may map to
/// several locations, and one location may hold blocks from several
/// elements, each mapped separately.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SourceMap {
    mappings: Vec<SourceMapping>,
}

impl SourceMap {
    /// An empty map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that the body at `pointer` came from `source`, or from block
    /// `block` of it.
    pub fn push(&mut self, pointer: impl Into<String>, source: SourceRef, block: Option<usize>) {
        self.mappings.push(SourceMapping {
            pointer: pointer.into(),
            source,
            block,
            loaded_tool: None,
        });
    }

    /// Every mapping, in the order recorded.
    #[must_use]
    pub fn mappings(&self) -> &[SourceMapping] {
        &self.mappings
    }

    /// Link mapped capability sources to their logical tool names in sequence
    /// order. This works for inline declarations and fallback manuals alike.
    pub fn record_tool_loads(&mut self, request: &CanonicalRequest) {
        let loads: std::collections::BTreeMap<_, _> = request
            .items
            .iter()
            .filter_map(|item| {
                let load = item.tool_load.as_ref()?;
                Some((&item.source, &load.name))
            })
            .collect();
        for mapping in &mut self.mappings {
            mapping.loaded_tool = loads.get(&mapping.source).copied().cloned();
        }
    }

    /// The mapping for exactly `pointer`, if any.
    #[must_use]
    pub fn resolve(&self, pointer: &str) -> Option<&SourceMapping> {
        self.mappings
            .iter()
            .find(|mapping| mapping.pointer == pointer)
    }

    /// Every mapping from `source`, in the order recorded.
    pub fn locate<'a>(&'a self, source: &'a SourceRef) -> impl Iterator<Item = &'a SourceMapping> {
        self.mappings
            .iter()
            .filter(move |mapping| &mapping.source == source)
    }
}

/// One entry of a [`SourceMap`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMapping {
    /// A JSON Pointer into the lowered body.
    pub pointer: String,
    /// The element the body part came from.
    pub source: SourceRef,
    /// The block within that element's item, when the part is one block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<usize>,
    /// Qualified name for a tool capability delivered at this location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_tool: Option<String>,
}

/// A material change an adapter made while lowering (spec section 13.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transformation {
    /// The element that was changed.
    pub source: SourceRef,
    /// The block within that element's item, when only one block changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<usize>,
    /// What was done.
    #[serde(flatten)]
    pub change: Change,
}

/// What a [`Transformation`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "change", rename_all = "snake_case")]
pub enum Change {
    /// Content was cut short.
    Truncated {
        /// Size before, in bytes of UTF-8 or of decoded media.
        original_bytes: u64,
        /// Size sent.
        kept_bytes: u64,
        /// Why.
        reason: String,
    },
    /// A provider-bound block was not replayed because the item is a copy,
    /// comes from another epoch, or the target model cannot read it
    /// (spec section 4.5).
    OmittedBound,
    /// Content was left out for another reason, such as an image sent to a
    /// model without image input.
    Omitted {
        /// Why.
        reason: String,
    },
    /// A cache breakpoint the request asked for was not sent, for example
    /// because no block of the element could carry it or the request
    /// carried more than the provider allows. The element's content was
    /// sent; only the breakpoint is missing.
    CacheBreakpointDropped {
        /// Why.
        reason: String,
    },
    /// Content was sent in a different form, such as a system item sent as
    /// user text.
    Converted {
        /// What was done.
        reason: String,
    },
}

/// A secret value, such as an API key. Its `Debug` output hides the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wrap a secret.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret itself. Keep it out of logs.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Credentials for one request. The adapter decides how to present them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Credentials {
    /// No credentials, for local servers that need none.
    #[default]
    None,
    /// An API key, sent the way the provider expects.
    ApiKey(Secret),
    /// An OAuth access token, sent as a bearer token.
    BearerToken(Secret),
}

/// An opaque, session-scoped fingerprint of a registered account and deployment
/// for matching journaled health observations after a restart. Credentials and
/// endpoint fields are never serialized. A transport without a stable scope
/// cannot import an earlier registration's cooldown.
#[must_use]
pub fn registration_fingerprint(
    session: &[u8],
    adapter: &dyn ProviderAdapter,
    credential: &Credentials,
) -> Option<String> {
    let scope = adapter.deployment_scope()?;
    let (kind, secret) = match credential {
        Credentials::None => (b"none".as_slice(), ""),
        Credentials::ApiKey(secret) => (b"api_key".as_slice(), secret.expose()),
        Credentials::BearerToken(secret) => (b"bearer".as_slice(), secret.expose()),
    };
    let key = blake3::derive_key("Verona provider health registration v1", secret.as_bytes());
    let mut hash = blake3::Hasher::new_keyed(&key);
    let info = adapter.info();
    for field in [session, kind, info.id.as_bytes(), info.version.as_bytes()]
        .into_iter()
        .chain(scope)
    {
        hash.update(&(field.len() as u64).to_le_bytes());
        hash.update(field);
    }
    Some(hash.finalize().to_hex().to_string())
}

/// Tells a stream to stop. Clones share one signal; cancelling is permanent.
///
/// ```
/// use verona_provider::adapter::CancelToken;
///
/// let token = CancelToken::new();
/// let watcher = token.clone();
/// assert!(!watcher.is_cancelled());
/// token.cancel();
/// assert!(watcher.is_cancelled());
/// futures::executor::block_on(watcher.cancelled()); // Returns at once.
/// ```
#[derive(Debug, Clone)]
pub struct CancelToken {
    signal: Arc<watch::Sender<bool>>,
}

impl CancelToken {
    /// A token that has not been cancelled.
    #[must_use]
    pub fn new() -> Self {
        Self {
            signal: Arc::new(watch::Sender::new(false)),
        }
    }

    /// Cancel every clone of this token.
    pub fn cancel(&self) {
        self.signal.send_replace(true);
    }

    /// Whether the token has been cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.signal.borrow()
    }

    /// Wait until the token is cancelled.
    pub async fn cancelled(&self) {
        let mut receiver = self.signal.subscribe();
        // The sender lives as long as `self`, so waiting cannot fail.
        let _ = receiver.wait_for(|cancelled| *cancelled).await;
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use verona_content::item::{Item, Role};

    use crate::request::RequestItem;

    #[test]
    fn transformations_round_trip_flat() {
        let changes = vec![
            Transformation {
                source: "e1".into(),
                block: Some(0),
                change: Change::OmittedBound,
            },
            Transformation {
                source: "e2".into(),
                block: None,
                change: Change::Truncated {
                    original_bytes: 10_000,
                    kept_bytes: 4_000,
                    reason: "tool output over budget".into(),
                },
            },
            Transformation {
                source: "e3".into(),
                block: Some(1),
                change: Change::Omitted {
                    reason: "model has no image input".into(),
                },
            },
            Transformation {
                source: "e4".into(),
                block: None,
                change: Change::Converted {
                    reason: "system item sent as user text".into(),
                },
            },
            Transformation {
                source: "e5".into(),
                block: None,
                change: Change::CacheBreakpointDropped {
                    reason: "over the per-request limit".into(),
                },
            },
        ];
        assert_eq!(
            serde_json::to_value(&changes[0]).expect("serialize"),
            json!({"source": "e1", "block": 0, "change": "omitted_bound"})
        );
        assert_eq!(
            serde_json::to_value(&changes[4]).expect("serialize"),
            json!({
                "source": "e5",
                "change": "cache_breakpoint_dropped",
                "reason": "over the per-request limit"
            })
        );
        let json = serde_json::to_string(&changes).expect("serialize");
        let back: Vec<Transformation> = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, changes);
    }

    #[test]
    fn source_maps_resolve_and_locate() {
        let mut map = SourceMap::new();
        map.push("/messages/0", "e1".into(), None);
        map.push("/messages/1/content/0", "e2".into(), Some(0));
        map.push("/messages/1/content/1", "e3".into(), Some(0));
        map.push("/messages/2/content/0", "e2".into(), Some(1));

        assert_eq!(
            map.resolve("/messages/1/content/1")
                .map(|mapping| mapping.source.as_str()),
            Some("e3")
        );
        assert!(map.resolve("/messages/9").is_none());
        let e2 = SourceRef::new("e2");
        let pointers: Vec<_> = map.locate(&e2).map(|m| m.pointer.as_str()).collect();
        assert_eq!(pointers, ["/messages/1/content/0", "/messages/2/content/0"]);

        let json = serde_json::to_string(&map).expect("serialize");
        assert_eq!(
            serde_json::from_str::<SourceMap>(&json).expect("deserialize"),
            map
        );
    }

    #[test]
    fn unaccounted_sources_exclude_mapped_and_transformed() {
        let mut request = CanonicalRequest::new("m");
        for id in ["e1", "e2", "e3"] {
            request
                .items
                .push(RequestItem::new(id, Item::text(Role::User, id)));
        }
        let mut map = SourceMap::new();
        map.push("/messages/0", "e1".into(), None);
        let mut lowered = LoweredRequest::new(AdapterInfo::new("t", "0"), "m".into(), "{}", map);
        lowered.transformations.push(Transformation {
            source: "e3".into(),
            block: None,
            change: Change::Omitted {
                reason: "test".into(),
            },
        });
        assert_eq!(
            lowered.unaccounted_sources(&request),
            [&SourceRef::new("e2")]
        );
    }

    #[test]
    fn secrets_stay_out_of_debug_output() {
        let credentials = Credentials::ApiKey(Secret::new("sk-very-secret"));
        let shown = format!("{credentials:?}");
        assert!(!shown.contains("sk-very-secret"), "{shown}");
        let Credentials::ApiKey(secret) = credentials else {
            unreachable!()
        };
        assert_eq!(secret.expose(), "sk-very-secret");
    }

    #[tokio::test]
    async fn cancelling_wakes_a_waiting_task() {
        let token = CancelToken::new();
        let waiter = tokio::spawn({
            let token = token.clone();
            async move { token.cancelled().await }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        token.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("woke in time")
            .expect("task finished");
        assert!(token.is_cancelled());
    }

    #[test]
    fn adapters_are_object_safe() {
        fn takes(_: Option<&dyn ProviderAdapter>) {}
        takes(None);
    }
}

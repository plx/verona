//! Google Gemini's stateless streaming `GenerateContent` API (#158).
//!
//! Native parts keep function IDs, thought signatures, and cache/usage
//! accounting together. An invocation needs no remote conversation handle.
//!
//! # Errors
//!
//! A rejected request and an error frame in the stream carry the same Google
//! RPC error. Its `status` tag, details and message decide first:
//!
//! - `UNAUTHENTICATED`, `PERMISSION_DENIED`, a 401, a 403 and a rejected API
//!   key, which Google sends as an `INVALID_ARGUMENT`, are
//!   [`Auth`](ProviderError::Auth).
//! - `RESOURCE_EXHAUSTED` is [`RateLimited`](ProviderError::RateLimited) and
//!   `UNAVAILABLE` is [`Overloaded`](ProviderError::Overloaded).
//! - A message saying that the input token count exceeds the limit is
//!   [`ContextTooLong`](ProviderError::ContextTooLong), unless the status is
//!   429 or 503.
//! - `DEADLINE_EXCEEDED` is [`Network`](ProviderError::Network): the request
//!   ran out of time, as when the client's own timeout ends it.
//! - `INVALID_ARGUMENT`, `NOT_FOUND` and `FAILED_PRECONDITION` are
//!   [`InvalidRequest`](ProviderError::InvalidRequest).
//!
//! With `x-should-retry: false`, a rejected request with
//! `RESOURCE_EXHAUSTED`, `UNAVAILABLE` or `DEADLINE_EXCEEDED` keeps its
//! variant and is not retried.
//!
//! Anything else takes the
//! [shared default](verona_provider::error#status-mapping) for its HTTP
//! status, or for the `code` of an error frame. A frame without either is
//! [`Server`](ProviderError::Server). A 413 has no meaning of its own:
//! Google's [error reference](https://aistudio.google.com/docs/api-errors)
//! does not list it.

mod error;
mod lower;
mod stream;
#[cfg(test)]
mod tests;

use std::{pin::pin, sync::Arc};

use futures::{
    StreamExt, TryStreamExt,
    future::{self, Either},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_catalog::model::{Catalog, CatalogError, MediaInputs, Model};
use verona_content::block::ToolCallBlock;
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
        WireDialect,
    },
    error::{LowerError, ProviderError},
    http::{CredentialHeader, HttpClient, HttpConfig, HttpError, HttpResponse},
    ratelimit::{QuotaScope, TokenBudget},
    request::CanonicalRequest,
    sse::decoded_stream,
};
use verona_types::{
    GOOGLE_ADAPTER, HttpEndpoint, InvalidEndpoint, ModelId, ProviderId,
    endpoint::{IntoEndpoint, TlsOrLoopback},
};

// Earlier models may omit a call ID. Keep the deterministic pairing key
// local to Verona and omit it on both sides of the replayed exchange.
const GENERATED_ID: &str = "verona-gemini:";

fn function_call(call: &ToolCallBlock) -> Value {
    let mut value = json!({"name":call.name,"args":call.arguments});
    if !call.id.as_str().starts_with(GENERATED_ID) {
        value["id"] = json!(call.id);
    }
    json!({"functionCall":value})
}

// A signature is inseparable from the native part it signed. Check the
// entire part, including arguments, without duplicating private content.
fn signed_part(mut part: Value) -> Value {
    // A journal round trip or a different feature set for serde_json can
    // reorder object fields. Array order and every field value still count.
    part.sort_all_objects();
    let kind = if part["thought"] == true {
        "thought"
    } else {
        "signed"
    };
    let digest = blake3::hash(part.to_string().as_bytes());
    json!({"kind":kind,"digest":digest.to_string()})
}

/// API root including the native service version.
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Client configuration failed before any provider request.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The built-in model catalog could not be read.
    #[error("invalid bundled model catalog")]
    Catalog(#[from] CatalogError),
    /// A credential-free HTTPS root or local HTTP fixture root is required.
    #[error("invalid Gemini API base URL")]
    Endpoint(#[from] InvalidEndpoint),
    /// Shared transport initialization failed.
    #[error("cannot initialize Gemini HTTP transport")]
    Http(#[source] HttpError),
}

/// A Gemini streaming client. Static API keys are supplied per invocation.
/// Clones share the HTTP pool. Redirects and transport-level retries are off.
#[derive(Clone)]
pub struct GeminiClient {
    http: HttpClient,
    root: HttpEndpoint<TlsOrLoopback>,
    catalog: Arc<Catalog>,
}

impl std::fmt::Debug for GeminiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiClient")
            .field("root", &self.root)
            .field("catalog_models", &self.catalog.len())
            .finish_non_exhaustive()
    }
}

impl GeminiClient {
    /// Connect to the public Gemini API when a prepared request is dispatched.
    ///
    /// # Errors
    /// Returns an error if the HTTP configuration or bundled catalog cannot be initialized.
    pub fn new() -> Result<Self, ClientError> {
        Self::with_config(HttpConfig::default())
    }

    /// Use the supplied connection timeouts and proxy settings.
    ///
    /// # Errors
    /// Returns an error if the HTTP configuration or bundled catalog cannot be initialized.
    pub fn with_config(config: HttpConfig) -> Result<Self, ClientError> {
        Ok(Self {
            http: HttpClient::single_request(config).map_err(ClientError::Http)?,
            root: DEFAULT_BASE_URL.parse()?,
            catalog: Arc::new(verona_catalog::snapshot::bundled()?),
        })
    }

    /// Use the session's catalog for native Google media support. Cloning
    /// the client and replacing this catalog keeps the same connection pool.
    #[must_use]
    pub fn with_catalog(mut self, catalog: Arc<Catalog>) -> Self {
        self.catalog = catalog;
        self
    }

    // Unknown models keep the original native profile, as do transports
    // that explicitly use capabilities_for and lower_request.
    fn media_inputs(&self, model: &ModelId) -> Option<MediaInputs> {
        self.catalog
            .get(ProviderId::GOOGLE, model)
            .map(Model::media_inputs)
    }

    /// Supply a versioned native API root, for example a local fixture server.
    ///
    /// # Errors
    /// Rejects embedded credentials, queries, fragments and non-HTTPS URLs
    /// except HTTP on a loopback address.
    pub fn with_base_url(
        mut self,
        root: impl IntoEndpoint<TlsOrLoopback>,
    ) -> Result<Self, ClientError> {
        self.root = root.into_endpoint()?;
        Ok(self)
    }

    fn build(
        &self,
        request: &LoweredRequest,
        credentials: &Credentials,
    ) -> Result<reqwest::Request, ProviderError> {
        // Version 1 bodies are already frozen. Send them verbatim, even if
        // the current catalog would reject the corresponding input.
        if request.adapter.id != *GOOGLE_ADAPTER
            || !matches!(
                request.adapter.version.as_str(),
                ORIGINAL_VERSION | ADAPTER_VERSION
            )
            || !request.headers.is_empty()
            || !valid_model(request.model.as_str())
        {
            return Err(error::invalid("invalid frozen Gemini request"));
        }
        let Credentials::ApiKey(key) = credentials else {
            return Err(error::auth());
        };
        let header = CredentialHeader::Raw
            .build(key)
            .map_err(|error| error::unusable_key(&error))?;
        let mut url = self.root.as_url().clone();
        url.path_segments_mut()
            .map_err(|()| error::invalid("invalid Gemini API root"))?
            .pop_if_empty()
            .push("models")
            .push(&format!("{}:streamGenerateContent", request.model));
        url.set_query(Some("alt=sse"));
        #[expect(
            clippy::map_err_ignore,
            reason = "every part was checked before, and reqwest's error can quote the endpoint"
        )]
        self.http
            .post(url)
            .header("x-goog-api-key", header)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream")
            .body(request.body.clone())
            .build()
            .map_err(|_| error::invalid("invalid Gemini HTTP request"))
    }
}

fn valid_function(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

fn valid_model(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

const ORIGINAL_VERSION: &str = "gemini-generate-content-v1";

/// Native Google lowering with catalog media checks and titled tool files.
pub const ADAPTER_VERSION: &str = "gemini-generate-content-v2";

/// Revision of [`lower_request`] embedded by Vertex. This profile keeps the
/// original inline media rules independently of the native Google catalog.
pub const LOWER_REQUEST_VERSION: &str = ORIGINAL_VERSION;

/// The `GenerateContent` profile for transports such as Vertex. Native
/// Google additionally checks the session catalog for image and PDF input.
#[must_use]
pub fn capabilities_for(model: &ModelId) -> Capabilities {
    Capabilities {
        images: true,
        documents: true,
        reasoning: lower::reasoning_supported(model.as_str()),
        parallel_tool_calls: true,
        ..Capabilities::default()
    }
}

/// Prepare a native `GenerateContent` body for a transport such as Vertex (#223).
/// The transport owns the URL and authentication. Thought signatures retain
/// their original Google provider and model bindings.
///
/// # Errors
/// Rejects invalid histories, model identifiers and unsupported controls.
pub fn lower_request(
    adapter: AdapterInfo,
    request: &CanonicalRequest,
) -> Result<LoweredRequest, LowerError> {
    lower::lower(adapter, request, None)
}

/// Decode a successful `GenerateContent` HTTP response over SSE.
pub fn decode_response(
    request: &LoweredRequest,
    response: HttpResponse,
    cancel: CancellationToken,
) -> ProviderStream {
    let decoder = stream::Decoder::new(request, response.request_id().cloned());
    let chunks = response.into_byte_stream().map_err(error::http);
    decoded_stream(decoder, chunks, cancel)
}

/// Extract the native output limit for admission to the shared rate limiter.
#[must_use]
pub fn budget(request: &LoweredRequest) -> TokenBudget {
    #[derive(Deserialize)]
    struct Body {
        #[serde(rename = "generationConfig")]
        generation: Generation,
    }
    #[derive(Deserialize)]
    struct Generation {
        #[serde(rename = "maxOutputTokens")]
        maximum: u64,
    }
    let mut budget = TokenBudget::for_request(request);
    if let Ok(body) = serde_json::from_slice::<Body>(&request.body) {
        budget.output = body.generation.maximum;
    }
    budget
}

impl ProviderAdapter for GeminiClient {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new(GOOGLE_ADAPTER.clone(), ADAPTER_VERSION)
    }

    fn deployment_scope(&self) -> Option<Vec<&[u8]>> {
        Some(vec![self.root.as_str().as_bytes()])
    }

    fn capabilities(&self, model: &ModelId) -> Capabilities {
        let mut capabilities = capabilities_for(model);
        if let Some(inputs) = self.media_inputs(model) {
            capabilities.images = inputs.images;
            capabilities.documents = inputs.pdfs;
        }
        capabilities
    }

    fn uses_inline_media_types(&self) -> bool {
        true
    }

    fn dialect(&self, _model: &ModelId) -> WireDialect {
        WireDialect::Gemini
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        lower::lower(self.info(), request, self.media_inputs(&request.model))
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        let http = self.http.clone();
        let prepared = self.build(&request, &credentials);
        let open = async move {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let response = {
                let send = pin!(http.execute_model(
                    prepared?,
                    QuotaScope::for_adapter(&GOOGLE_ADAPTER),
                    credentials,
                    budget(&request)
                ));
                match future::select(pin!(cancel.cancelled()), send).await {
                    Either::Left(_) => return Err(ProviderError::Cancelled),
                    Either::Right((response, _)) => response.map_err(error::http)?,
                }
            };
            Ok(decode_response(&request, response, cancel))
        };
        futures::stream::once(open).try_flatten().boxed()
    }
}

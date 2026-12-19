//! Google Gemini's stateless streaming `GenerateContent` API (#158).
//!
//! Native parts keep function IDs, thought signatures, and cache/usage
//! accounting together. An invocation needs no remote conversation handle.

mod error;
mod lower;
mod stream;
#[cfg(test)]
mod tests;

use std::pin::pin;

use futures::{
    StreamExt, TryStreamExt,
    future::{self, Either},
};
use reqwest::{Url, header::HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_content::block::ToolCallBlock;
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
        WireDialect,
    },
    error::{LowerError, ProviderError},
    http::{HttpClient, HttpConfig, HttpError, HttpResponse},
    ratelimit::TokenBudget,
    request::CanonicalRequest,
    sse::decoded_stream,
};
use verona_types::ModelId;

/// Verona provider ID for the Gemini Developer API.
pub const PROVIDER: &str = "google";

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
    /// A credential-free HTTPS root or local HTTP fixture root is required.
    #[error("invalid Gemini API base URL")]
    Endpoint,
    /// Shared transport initialization failed.
    #[error("cannot initialize Gemini HTTP transport")]
    Http(#[source] HttpError),
}

/// A Gemini streaming client. Static API keys are supplied per invocation.
/// Clones share the HTTP pool. Redirects and transport-level retries are off.
#[derive(Debug, Clone)]
pub struct GeminiClient {
    http: HttpClient,
    root: Url,
}

impl GeminiClient {
    /// Connect to the public Gemini API when a prepared request is dispatched.
    ///
    /// # Errors
    /// Returns an error if the HTTP configuration cannot be initialized.
    pub fn new() -> Result<Self, ClientError> {
        Self::with_config(HttpConfig::default())
    }

    /// Use the supplied connection timeouts and proxy settings.
    ///
    /// # Errors
    /// Returns an error if the HTTP configuration cannot be initialized.
    pub fn with_config(config: HttpConfig) -> Result<Self, ClientError> {
        Ok(Self {
            http: HttpClient::single_request(config).map_err(ClientError::Http)?,
            root: Url::parse(DEFAULT_BASE_URL).map_err(|_| ClientError::Endpoint)?,
        })
    }

    /// Supply a versioned native API root, for example a local fixture server.
    ///
    /// # Errors
    /// Rejects embedded credentials, queries, fragments and non-HTTPS URLs
    /// except HTTP on a loopback address.
    pub fn with_base_url(mut self, root: &str) -> Result<Self, ClientError> {
        let url = Url::parse(root).map_err(|_| ClientError::Endpoint)?;
        let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if !(url.scheme() == "https" || (url.scheme() == "http" && local))
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ClientError::Endpoint);
        }
        self.root = url;
        Ok(self)
    }

    fn build(
        &self,
        request: &LoweredRequest,
        credentials: &Credentials,
    ) -> Result<reqwest::Request, ProviderError> {
        if request.adapter != self.info()
            || !request.headers.is_empty()
            || !valid_model(request.model.as_str())
        {
            return Err(error::invalid("invalid frozen Gemini request"));
        }
        let Credentials::ApiKey(key) = credentials else {
            return Err(error::auth());
        };
        if key.expose().trim().is_empty() {
            return Err(error::auth());
        }
        let mut header = HeaderValue::from_str(key.expose()).map_err(|_| error::auth())?;
        header.set_sensitive(true);
        let mut url = self.root.clone();
        url.path_segments_mut()
            .map_err(|()| error::invalid("invalid Gemini API root"))?
            .pop_if_empty()
            .push("models")
            .push(&format!("{}:streamGenerateContent", request.model));
        url.set_query(Some("alt=sse"));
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

/// Protocol revision shared with transports using the same Gemini wire format.
pub const ADAPTER_VERSION: &str = "gemini-generate-content-v1";

/// Capabilities of the native `GenerateContent` adapter for this model.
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
    lower::lower(adapter, request)
}

/// Decode a successful `GenerateContent` HTTP response over SSE.
pub fn decode_response(
    request: &LoweredRequest,
    response: HttpResponse,
    cancel: CancellationToken,
) -> ProviderStream {
    let decoder = stream::Decoder::new(request, response.request_id().map(str::to_owned));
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
        AdapterInfo::new(PROVIDER, ADAPTER_VERSION)
    }

    fn deployment_scope(&self) -> Option<Vec<&[u8]>> {
        Some(vec![self.root.as_str().as_bytes()])
    }

    fn capabilities(&self, model: &ModelId) -> Capabilities {
        capabilities_for(model)
    }

    fn dialect(&self, _model: &ModelId) -> WireDialect {
        WireDialect::Gemini
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        lower_request(self.info(), request)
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
                let send =
                    pin!(http.execute_model(prepared?, PROVIDER, credentials, budget(&request)));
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

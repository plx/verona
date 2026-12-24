//! The Anthropic Messages client.
//!
//! Owned by #93: Anthropic: client with auth, error mapping, and usage.
//!
//! [`AnthropicClient`] is the adapter's [`ProviderAdapter`]: it lowers with
//! [`crate::lower`], sends the lowered request to `POST /v1/messages` through
//! the shared [`HttpClient`], decodes the streamed response with
//! [`crate::stream`], and maps every failure with [`crate::error`].
//!
//! # Requests
//!
//! Each request carries:
//!
//! - the lowered request's own headers, which hold `anthropic-version` and,
//!   when the request's extras name betas, `anthropic-beta`;
//! - `content-type: application/json`;
//! - the credentials: an API key as `x-api-key`, an OAuth access token as
//!   `Authorization: Bearer`, or nothing for [`Credentials::None`], which
//!   suits a local proxy that adds its own.
//!
//! The body is the lowered body, byte for byte. Credentials go only into
//! header values marked sensitive, so the `Debug` output of a built request
//! shows `Sensitive` in their place. The client itself holds no credentials:
//! they come with each call, and [`resolve_credentials`] gets them from the
//! credentials crate.
//!
//! # Base URL
//!
//! Requests go to [`DEFAULT_BASE_URL`] unless
//! [`with_base_url`](AnthropicClient::with_base_url) names another, such as a
//! proxy, a gateway or a mock server in tests. `/v1/messages` is appended to
//! the base URL's path, so a gateway that serves the API under a prefix
//! works.
//!
//! # Model catalog
//!
//! Which models accept image and document input, and the request-wide image
//! and PDF page limit, come from the client's model catalog. A new client
//! reads the bundled snapshot. [`with_catalog`](AnthropicClient::with_catalog)
//! replaces it, for example with a session's catalog after `verona models
//! refresh`, so that capability reports and lowering agree with role
//! resolution.
//!
//! # Usage
//!
//! Token counts arrive as [`Usage`](verona_provider::event::ProviderEvent::Usage)
//! events: one from `message_start` with the input and cache counts, and
//! running totals from each `message_delta`. See [`crate::stream`] for what
//! each count means.
//!
//! # Example
//!
//! ```no_run
//! use futures::StreamExt;
//! use tokio_util::sync::CancellationToken;
//! use verona_content::item::{Item, Role};
//! use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
//! use verona_provider::adapter::ProviderAdapter;
//! use verona_provider::event::ResponseAccumulator;
//! use verona_provider::request::{CanonicalRequest, RequestItem};
//! use verona_provider_anthropic::client::{AnthropicClient, resolve_credentials};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let client = AnthropicClient::new()?;
//! let credentials = resolve_credentials(&CredentialResolver::new(CredentialsConfig::default()))?;
//!
//! let mut request = CanonicalRequest::new("claude-opus-5-5");
//! request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hello.")));
//! let lowered = client.lower(&request)?;
//!
//! let mut events = client.stream(lowered, credentials, CancellationToken::new());
//! let mut response = ResponseAccumulator::new();
//! while let Some(event) = events.next().await {
//!     response.apply(&event?)?;
//! }
//! let response = response.finish();
//! println!("{:?} after {:?} output tokens", response.stop, response.usage.output_tokens);
//! # Ok(())
//! # }
//! ```

mod count;

use std::fmt;
use std::pin::pin;
use std::sync::Arc;

use futures::future::{self, Either};
use futures::stream::{self, StreamExt};
use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::Url;
use tokio_util::sync::CancellationToken;
use verona_catalog::model::Catalog;
use verona_credentials::resolve::{CredentialError, CredentialResolver, EnvSource};
use verona_log::{CorrelationInput, CorrelationWriter, Loggable, ModelLabels, RenderResult};
use verona_provider::adapter::{
    AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
    WireDialect,
};
use verona_provider::error::{ErrorDetail, LowerError, ProviderError};
use verona_provider::http::{CredentialHeader, HttpClient, HttpConfig, HttpError};
use verona_provider::ratelimit::{QuotaScope, TokenBudget};
use verona_provider::request::CanonicalRequest;
use verona_types::{
    ANTHROPIC_ADAPTER, AdapterId, HttpEndpoint, InvalidEndpoint, ModelId, ProviderId,
    endpoint::{ApiRoot, IntoEndpoint},
    error::ErrorChain,
    secret::Secret,
};

use crate::error::map_http_error;
use crate::lower::{self, MAX_CACHE_BREAKPOINTS};
use crate::stream::StreamDecoder;

/// The Claude API's base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// The Messages endpoint's path, relative to the base URL.
pub const MESSAGES_PATH: &str = "v1/messages";

/// The header that carries an API key.
pub const API_KEY_HEADER: &str = "x-api-key";

/// A log-only view of the upstream ID. The decoder keeps the original.
#[derive(Loggable)]
#[loggable(
    sensitive,
    correlate,
    reason = "Join Anthropic responses within this run"
)]
struct RequestId<'a>(&'a str);

impl CorrelationInput for RequestId<'_> {
    const DOMAIN: &'static str = "verona/provider-request/v1";

    fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
        input.component(ProviderId::ANTHROPIC.as_bytes())?;
        input.component(self.0.as_bytes())
    }
}

// Omit the field altogether if there was no upstream ID. Logging the
// Option would expose its shape and give the tag a different spelling.
macro_rules! response_event {
    ($message:tt, $id:expr; $($fields:tt)+) => {
        if let Some(id) = $id {
            verona_log::debug!($message; request_id = RequestId(id.as_str()), $($fields)+);
        } else {
            verona_log::debug!($message; $($fields)+);
        }
    };
}

/// Why an [`AnthropicClient`] could not be built.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The base URL cannot address the Messages endpoint.
    #[error("invalid Anthropic base URL")]
    InvalidBaseUrl(#[from] InvalidEndpoint),
    /// The HTTP client could not be built.
    #[error(transparent)]
    Http(#[from] HttpError),
}

/// Sends Messages requests and decodes their streamed responses.
///
/// Cloning is cheap and shares the connection pool. The client holds no
/// credentials, so its `Debug` output has none to show.
#[derive(Clone)]
pub struct AnthropicClient {
    http: HttpClient,
    base_url: HttpEndpoint<ApiRoot>,
    messages_url: Url,
    catalog: Arc<Catalog>,
}

// Summarize the catalog, whose own `Debug` lists every model (#975).
impl fmt::Debug for AnthropicClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            http,
            base_url,
            messages_url,
            catalog,
        } = self;
        f.debug_struct("AnthropicClient")
            .field("http", http)
            .field("base_url", base_url)
            .field("messages_url", messages_url)
            .field("catalog_models", &catalog.len())
            .field("catalog_snapshot_date", &catalog.snapshot_date())
            .finish_non_exhaustive()
    }
}

impl AnthropicClient {
    /// A client for [`DEFAULT_BASE_URL`] over an [`HttpClient`] with the
    /// default [`HttpConfig`].
    ///
    /// # Errors
    ///
    /// [`ClientError::Http`] if the HTTP client cannot be built, for example
    /// because a proxy environment variable holds an unparsable URL.
    pub fn new() -> Result<Self, ClientError> {
        Ok(Self::with_http(HttpClient::new(HttpConfig::default())?))
    }

    /// A client for [`DEFAULT_BASE_URL`] over `http`, which may be shared
    /// with other adapters. It reads the bundled model catalog.
    ///
    /// # Panics
    ///
    /// Only if [`DEFAULT_BASE_URL`] stopped being a valid URL that can have a
    /// path.
    #[must_use]
    #[expect(
        clippy::expect_used,
        reason = "DEFAULT_BASE_URL is a fixed https URL, so it parses and can have a path"
    )]
    pub fn with_http(http: HttpClient) -> Self {
        let base_url = HttpEndpoint::new(DEFAULT_BASE_URL).expect("DEFAULT_BASE_URL parses");
        let messages_url = messages_url(&base_url).expect("DEFAULT_BASE_URL can have a path");
        Self {
            http,
            base_url,
            messages_url,
            catalog: lower::bundled_catalog(),
        }
    }

    /// Read model capabilities from `catalog` instead of the bundled
    /// snapshot: which models accept image and document input, and the
    /// request-wide image and PDF page limit.
    /// [`capabilities`](ProviderAdapter::capabilities) reports them and
    /// [`lower`](ProviderAdapter::lower) enforces them.
    #[must_use]
    pub fn with_catalog(mut self, catalog: Arc<Catalog>) -> Self {
        self.catalog = catalog;
        self
    }

    /// Send requests to `base_url` instead, such as a proxy or a mock
    /// server.
    ///
    /// # Errors
    ///
    /// [`ClientError::InvalidBaseUrl`] unless `base_url` is an absolute
    /// `http` or `https` URL with no user name, password, query or fragment.
    /// Credentials belong in [`Credentials`], where they stay out of logs,
    /// not in the URL.
    pub fn with_base_url(
        mut self,
        base_url: impl IntoEndpoint<ApiRoot>,
    ) -> Result<Self, ClientError> {
        let base_url = base_url.into_endpoint()?;
        self.messages_url = messages_url(&base_url)?;
        self.base_url = base_url;
        Ok(self)
    }

    /// The base URL requests go to.
    #[must_use]
    pub fn base_url(&self) -> &Url {
        self.base_url.as_url()
    }

    /// The Messages endpoint's full URL.
    #[must_use]
    pub fn messages_url(&self) -> &Url {
        &self.messages_url
    }

    /// The HTTP client requests go through.
    #[must_use]
    pub fn http(&self) -> &HttpClient {
        &self.http
    }

    /// Build the HTTP request that [`stream`](ProviderAdapter::stream) would
    /// send for `request` with `credentials`, without sending it.
    ///
    /// The credential header is marked sensitive, so the request's `Debug`
    /// output does not show it.
    ///
    /// # Errors
    ///
    /// [`ProviderError::InvalidRequest`], with no status, when `request` was
    /// lowered by another adapter, when its headers are not valid HTTP
    /// headers or try to carry credentials, or when an API key or bearer token
    /// is blank or invalid as a header. Errors never include a credential.
    pub fn build_request(
        &self,
        request: &LoweredRequest,
        credentials: &Credentials,
    ) -> Result<reqwest::Request, ProviderError> {
        self.build_post(
            self.messages_url.clone(),
            &request.adapter.id,
            &request.headers,
            request.body.clone(),
            credentials,
        )
    }

    fn build_post(
        &self,
        url: Url,
        adapter: &AdapterId,
        request_headers: &[(String, String)],
        body: bytes::Bytes,
        credentials: &Credentials,
    ) -> Result<reqwest::Request, ProviderError> {
        if adapter != &*ANTHROPIC_ADAPTER {
            return Err(invalid_request(format!(
                "the request was lowered by the {adapter} adapter, not {}",
                *ANTHROPIC_ADAPTER
            )));
        }
        let mut headers = HeaderMap::new();
        for (name, value) in request_headers {
            #[expect(
                clippy::map_err_ignore,
                reason = "http's error says only that the name is invalid"
            )]
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                invalid_request(format!(
                    "lowered header {name:?} is not a valid header name"
                ))
            })?;
            if name == AUTHORIZATION || name == API_KEY_HEADER {
                return Err(invalid_request(format!(
                    "lowered header {name} would carry credentials; pass them as Credentials"
                )));
            }
            #[expect(
                clippy::map_err_ignore,
                reason = "http's error says only that the value is invalid"
            )]
            let value = HeaderValue::from_str(value).map_err(|_| {
                invalid_request(format!("lowered header {name} has an invalid value"))
            })?;
            headers.append(name, value);
        }
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        match credentials {
            Credentials::None => {}
            Credentials::ApiKey(key) => {
                let value = CredentialHeader::Raw.build(key).map_err(|error| {
                    invalid_request(format!(
                        "the API key is not a valid header value: {}",
                        ErrorChain::new(&error)
                    ))
                })?;
                headers.insert(API_KEY_HEADER, value);
            }
            Credentials::BearerToken(token) => {
                let value = CredentialHeader::Bearer.build(token).map_err(|error| {
                    invalid_request(format!(
                        "the bearer token is not a valid header value: {}",
                        ErrorChain::new(&error)
                    ))
                })?;
                headers.insert(AUTHORIZATION, value);
            }
        }
        self.http
            .post(url)
            .headers(headers)
            .body(body)
            .build()
            .map_err(|error| map_http_error(HttpError::Request(error)))
    }
}

impl ProviderAdapter for AnthropicClient {
    fn deployment_scope(&self) -> Option<Vec<&[u8]>> {
        Some(vec![self.messages_url.as_str().as_bytes()])
    }

    fn info(&self) -> AdapterInfo {
        lower::adapter_info()
    }

    fn dialect(&self, _model: &ModelId) -> WireDialect {
        WireDialect::Messages
    }

    /// What every current Claude model supports through the Messages API:
    /// prompt caching with up to [`MAX_CACHE_BREAKPOINTS`] breakpoints,
    /// reasoning controls, image and document input, and parallel tool
    /// calls. Image and document support and the media count limits come
    /// from the client's model catalog.
    fn capabilities(&self, model: &ModelId) -> Capabilities {
        let media = lower::media::support(&self.catalog, model.as_str());
        Capabilities {
            prompt_caching: true,
            max_cache_breakpoints: u32::try_from(MAX_CACHE_BREAKPOINTS).ok(),
            reasoning: true,
            images: media.images,
            documents: media.documents,
            media_limits: Some(verona_provider::adapter::MediaLimits {
                images: media.count_limit,
                pdf_pages: media.count_limit,
                inline_bytes: lower::media::MAX_REQUEST_BYTES,
            }),
            parallel_tool_calls: true,
        }
    }

    /// Lower with [`lower::lower_with_catalog`] and the client's model
    /// catalog. Other per-model rules come from its built-in table.
    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        lower::lower_with_catalog(request, &self.catalog).map_err(LowerError::from)
    }

    /// Send `request` and decode the streamed response.
    ///
    /// A failure before the response starts, such as an error status or a
    /// refused connection, is the stream's only item. Errors map as
    /// [`crate::error`] describes; the decoder's contract covers the rest.
    /// Cancelling while waiting for the response headers yields
    /// [`ProviderError::Cancelled`] without waiting further.
    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        let prepared = self.build_request(&request, &credentials);
        let budget = TokenBudget::for_request(&request);
        let http = self.http.clone();
        let model = request.model;
        let opening = async move {
            let prepared = prepared?;
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let label =
                || ModelLabels::new(&ProviderId::new(ProviderId::ANTHROPIC), &model).model();
            verona_log::debug!("sending Anthropic Messages request";
                model = label(), operation = public!(MESSAGES_PATH, "Fixed Messages endpoint path"));
            let response = {
                let quota = QuotaScope::for_adapter(&ANTHROPIC_ADAPTER);
                let send = pin!(http.execute_model(prepared, quota, credentials, budget));
                let cancelled = pin!(cancel.cancelled());
                match future::select(send, cancelled).await {
                    Either::Left((response, _)) => response,
                    Either::Right(((), _)) => return Err(ProviderError::Cancelled),
                }
            };
            let response = response.map_err(map_http_error).inspect_err(|error| {
                let detail = error.detail();
                let id = detail.and_then(|detail| detail.request_id.as_ref());
                if let Some(status) = detail.and_then(|detail| detail.status) {
                    response_event!("Anthropic Messages request failed", id; model = label(),
                        status, kind = public!(error.kind(), "Closed ProviderError variant"));
                } else {
                    response_event!("Anthropic Messages request failed", id; model = label(),
                        kind = public!(error.kind(), "Closed ProviderError variant"));
                }
            })?;
            let request_id = response.request_id().cloned();
            response_event!("Anthropic Messages response started", request_id.as_ref();
                model = label(), status = response.status());
            let chunks = response
                .into_byte_stream()
                .map(|chunk| chunk.map_err(map_http_error));
            Ok(StreamDecoder::new()
                .with_request_id(request_id)
                .into_stream(chunks, cancel))
        };
        stream::once(opening)
            .flat_map(|opened| match opened {
                Ok(events) => events,
                Err(error) => stream::iter([Err(error)]).boxed(),
            })
            .boxed()
    }
}

/// The Anthropic API key from `resolver`, as [`Credentials`] for
/// [`ProviderAdapter::stream`].
///
/// The key is resolved for the `anthropic` provider, through the chain
/// [`CredentialResolver`] documents: an override, `ANTHROPIC_API_KEY` (or the
/// configured variables), a key file, then a helper command.
///
/// # Errors
///
/// The resolver's [`CredentialError`], which names where it looked and never
/// the key.
pub fn resolve_credentials<E: EnvSource>(
    resolver: &CredentialResolver<E>,
) -> Result<Credentials, CredentialError> {
    let key = resolver.resolve(&ProviderId::new(ProviderId::ANTHROPIC))?;
    if matches!(key.source, verona_credentials::resolve::KeySource::OAuth(_)) {
        Ok(Credentials::BearerToken(key.key))
    } else {
        Ok(Credentials::ApiKey(key.key))
    }
}

/// `key` as API-key [`Credentials`], sent as the `x-api-key` header.
#[must_use]
pub fn api_key_credentials(key: &Secret) -> Credentials {
    Credentials::ApiKey(key.clone())
}

/// The Messages endpoint under `base_url`.
fn messages_url(base_url: &HttpEndpoint<ApiRoot>) -> Result<Url, ClientError> {
    Ok(base_url
        .clone()
        .append(MESSAGES_PATH.split('/'))?
        .into_url())
}

/// A request this client refused to send.
fn invalid_request(message: String) -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail::new(message))
}

#[cfg(test)]
mod tests {
    use verona_types::BilledTokens;

    use super::*;

    #[test]
    fn the_default_endpoint_is_the_claude_api() {
        let client = AnthropicClient::new().expect("client builds");
        assert_eq!(
            client.messages_url().as_str(),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn debug_output_summarizes_the_catalog() {
        let catalog = verona_catalog::snapshot::bundled().expect("bundled catalog");
        let debug = format!("{:?}", AnthropicClient::new().expect("client builds"));
        for shown in [
            format!("catalog_models: {}", catalog.len()),
            format!("catalog_snapshot_date: {:?}", catalog.snapshot_date()),
            "api.anthropic.com".to_owned(),
        ] {
            assert!(debug.contains(&shown), "no {shown} in {debug}");
        }
        for model in catalog.models() {
            assert!(!debug.contains(model.id.as_str()), "{} is listed", model.id);
        }
    }

    #[test]
    fn base_urls_keep_their_path_prefix() {
        let client = AnthropicClient::new().expect("client builds");
        for (base, expected) in [
            ("http://proxy.test/api", "http://proxy.test/api/v1/messages"),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080/v1/messages"),
            (
                "http://127.0.0.1:8080/",
                "http://127.0.0.1:8080/v1/messages",
            ),
            (
                "https://gateway.example/anthropic",
                "https://gateway.example/anthropic/v1/messages",
            ),
            (
                "https://gateway.example/anthropic/",
                "https://gateway.example/anthropic/v1/messages",
            ),
        ] {
            let client = client.clone().with_base_url(base).expect("valid base URL");
            assert_eq!(client.messages_url().as_str(), expected, "{base}");
        }
    }

    #[test]
    fn unusable_base_urls_are_refused_without_echoing_them() {
        let client = AnthropicClient::new().expect("client builds");
        for base in [
            "not a url",
            "http:///x",
            "https://",
            "ftp://example.com",
            "mailto:someone@example.com",
            "https://user:hunter2@gateway.example",
            "https://gateway.example/?key=hunter2",
            "https://gateway.example/#hunter2",
        ] {
            let error = client
                .clone()
                .with_base_url(base)
                .expect_err("refused base URL");
            assert!(
                matches!(error, ClientError::InvalidBaseUrl(_)),
                "{base}: {error}"
            );
            assert!(!error.to_string().contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn capabilities_cover_current_models() {
        let client = AnthropicClient::new().expect("client builds");
        let capabilities = client.capabilities(&"claude-opus-5-5".into());
        assert!(capabilities.prompt_caching);
        assert_eq!(capabilities.max_cache_breakpoints, Some(4));
        assert!(capabilities.reasoning && capabilities.images && capabilities.documents);
        assert!(capabilities.parallel_tool_calls);
        assert_eq!(client.info(), lower::adapter_info());
        let dialect = client.dialect(&"claude-opus-5-5".into());
        assert_eq!(dialect, WireDialect::Messages);
        assert_eq!(
            dialect.extras_key(&client.info().id),
            *verona_types::ANTHROPIC_NAMESPACE
        );
    }

    #[test]
    fn a_catalog_that_lists_a_new_model_enables_its_media_input() {
        use verona_catalog::model::Modality;
        use verona_content::{block::ContentBlock, item::Item};
        use verona_provider::request::RequestItem;

        const NEW: &str = "claude-fixture-9";
        // A 1x1 PNG.
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
        assert!(
            lower::bundled_catalog()
                .get(ProviderId::ANTHROPIC, NEW)
                .is_none()
        );
        // A copy of claude-haiku-4-5, renamed, as a refresh might list it.
        let catalog = {
            let bundled = lower::bundled_catalog();
            let mut model = bundled
                .get(ProviderId::ANTHROPIC, "claude-haiku-4-5")
                .expect("bundled model")
                .clone();
            model.id = ModelId::new(NEW);
            model.aliases.clear();
            model.modalities.input = vec![Modality::Text, Modality::Image, Modality::Pdf];
            Arc::new(
                Catalog::new(None, bundled.models().cloned().chain([model]))
                    .expect("valid catalog"),
            )
        };
        let bundled = AnthropicClient::new().expect("client builds");
        let refreshed = bundled.clone().with_catalog(catalog);

        let model = ModelId::from(NEW);
        let before = bundled.capabilities(&model);
        assert!(!before.images && !before.documents);
        let after = refreshed.capabilities(&model);
        assert!(after.images && after.documents);
        assert_eq!(after.media_limits.map(|limits| limits.images), Some(100));
        // A dated id falls back to the base id's entry.
        let dated = refreshed.capabilities(&ModelId::from("claude-fixture-9-20270101"));
        assert!(dated.images && dated.documents);

        let mut request = CanonicalRequest::new(NEW);
        request.items.push(RequestItem::new(
            "user",
            Item::user(vec![
                ContentBlock::text("Describe it."),
                ContentBlock::Image(verona_content::block::ImageBlock {
                    source: verona_content::block::MediaSource::Base64 {
                        media_type: verona_types::MediaType::IMAGE_PNG,
                        data: PNG.into(),
                    },
                }),
            ]),
        ));
        let refused = bundled.lower(&request).expect_err("no image input");
        assert!(
            refused
                .to_string()
                .contains("does not advertise this media input"),
            "{refused}"
        );
        let lowered = refreshed.lower(&request).expect("image input");
        let body: serde_json::Value = serde_json::from_slice(&lowered.body).expect("JSON body");
        assert_eq!(
            body["messages"][0]["content"][1],
            serde_json::json!({
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": PNG},
            })
        );
    }

    #[test]
    fn a_catalog_window_of_a_million_tokens_raises_the_media_limits() {
        let model = ModelId::from("claude-haiku-4-5");
        let models = lower::bundled_catalog()
            .models()
            .cloned()
            .map(|mut m| {
                if m.provider.as_str() == ProviderId::ANTHROPIC && m.id.as_str() == model.as_str() {
                    m.context_window = BilledTokens::new(1_000_000);
                }
                m
            })
            .collect::<Vec<_>>();
        let catalog = Arc::new(Catalog::new(None, models).expect("valid catalog"));
        let bundled = AnthropicClient::new().expect("client builds");
        let refreshed = bundled.clone().with_catalog(catalog);
        let limits = |client: &AnthropicClient| {
            let limits = client.capabilities(&model).media_limits.expect("limits");
            (limits.images, limits.pdf_pages)
        };
        assert_eq!(limits(&bundled), (100, 100));
        assert_eq!(limits(&refreshed), (600, 600));
    }
}

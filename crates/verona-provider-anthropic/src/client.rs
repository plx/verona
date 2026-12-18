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

use std::pin::pin;

use futures::future::{self, Either};
use futures::stream::{self, StreamExt};
use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::Url;
use tokio_util::sync::CancellationToken;
use verona_credentials::resolve::{CredentialError, CredentialResolver, EnvSource};
use verona_credentials::secret::{ApiKey, ExposeSecret};
use verona_provider::adapter::{
    AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
    Secret, WireDialect,
};
use verona_provider::error::{ErrorDetail, LowerError, ProviderError};
use verona_provider::http::{HttpClient, HttpConfig, HttpError};
use verona_provider::request::CanonicalRequest;
use verona_types::ModelId;

use crate::error::map_http_error;
use crate::lower::{self, MAX_CACHE_BREAKPOINTS, PROVIDER};
use crate::stream::StreamDecoder;

/// The Claude API's base URL.
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// The Messages endpoint's path, relative to the base URL.
pub const MESSAGES_PATH: &str = "v1/messages";

/// The header that carries an API key.
pub const API_KEY_HEADER: &str = "x-api-key";

/// Why an [`AnthropicClient`] could not be built.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The base URL cannot address the Messages endpoint.
    #[error("invalid Anthropic base URL: {reason}")]
    InvalidBaseUrl {
        /// What is wrong with it. Never the URL itself.
        reason: String,
    },
    /// The HTTP client could not be built.
    #[error(transparent)]
    Http(#[from] HttpError),
}

/// Sends Messages requests and decodes their streamed responses.
///
/// Cloning is cheap and shares the connection pool. The client holds no
/// credentials, so its `Debug` output has none to show.
#[derive(Debug, Clone)]
pub struct AnthropicClient {
    http: HttpClient,
    base_url: Url,
    messages_url: Url,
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
    /// with other adapters.
    #[must_use]
    pub fn with_http(http: HttpClient) -> Self {
        let base_url = Url::parse(DEFAULT_BASE_URL).unwrap_or_else(|_| unreachable!());
        let messages_url = messages_url(&base_url).unwrap_or_else(|_| unreachable!());
        Self {
            http,
            base_url,
            messages_url,
        }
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
    pub fn with_base_url(mut self, base_url: &str) -> Result<Self, ClientError> {
        let invalid = |reason: &str| ClientError::InvalidBaseUrl {
            reason: reason.to_owned(),
        };
        let base_url = Url::parse(base_url).map_err(|error| invalid(&error.to_string()))?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(invalid("the scheme must be http or https"));
        }
        if !base_url.username().is_empty() || base_url.password().is_some() {
            return Err(invalid(
                "it carries credentials; pass them as Credentials instead",
            ));
        }
        if base_url.query().is_some() || base_url.fragment().is_some() {
            return Err(invalid("it has a query or fragment"));
        }
        self.messages_url = messages_url(&base_url)?;
        self.base_url = base_url;
        Ok(self)
    }

    /// The base URL requests go to.
    #[must_use]
    pub fn base_url(&self) -> &Url {
        &self.base_url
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
    /// headers or try to carry credentials, or when the credentials are not
    /// a valid header value. Error messages never include a credential.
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
        adapter: &str,
        request_headers: &[(String, String)],
        body: bytes::Bytes,
        credentials: &Credentials,
    ) -> Result<reqwest::Request, ProviderError> {
        if adapter != PROVIDER {
            return Err(invalid_request(format!(
                "the request was lowered by the {adapter} adapter, not {PROVIDER}"
            )));
        }
        let mut headers = HeaderMap::new();
        for (name, value) in request_headers {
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
            let value = HeaderValue::from_str(value).map_err(|_| {
                invalid_request(format!("lowered header {name} has an invalid value"))
            })?;
            headers.append(name, value);
        }
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        match credentials {
            Credentials::None => {}
            Credentials::ApiKey(key) => {
                headers.insert(API_KEY_HEADER, sensitive(key.expose(), "the API key")?);
            }
            Credentials::BearerToken(token) => {
                let value = format!("Bearer {}", token.expose());
                headers.insert(AUTHORIZATION, sensitive(&value, "the bearer token")?);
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
    /// calls. Image and document support comes from the model catalog.
    fn capabilities(&self, model: &ModelId) -> Capabilities {
        let media = lower::media::support(model.as_str());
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

    /// Lower with [`lower::lower`], which takes per-model rules from its
    /// built-in table.
    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        lower::lower(request).map_err(LowerError::from)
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
        let budget = verona_provider::ratelimit::TokenBudget::for_request(&request);
        let http = self.http.clone();
        let model = request.model;
        let opening = async move {
            let prepared = prepared?;
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            tracing::debug!(%model, url = %prepared.url(), "sending Anthropic Messages request");
            let response = {
                let send = pin!(http.execute_model(prepared, "anthropic", credentials, budget));
                let cancelled = pin!(cancel.cancelled());
                match future::select(send, cancelled).await {
                    Either::Left((response, _)) => response,
                    Either::Right(((), _)) => return Err(ProviderError::Cancelled),
                }
            };
            let response = response.map_err(|error| {
                let error = map_http_error(error);
                tracing::debug!(%model, %error, "Anthropic Messages request failed");
                error
            })?;
            let request_id = response.request_id().map(str::to_owned);
            tracing::debug!(
                %model,
                request_id = request_id.as_deref().unwrap_or_default(),
                "Anthropic Messages response started"
            );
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
    let key = resolver.resolve(PROVIDER)?;
    if matches!(key.source, verona_credentials::resolve::KeySource::OAuth(_)) {
        Ok(Credentials::BearerToken(Secret::new(
            key.key.expose_secret(),
        )))
    } else {
        Ok(api_key_credentials(&key.key))
    }
}

/// `key` as API-key [`Credentials`], sent as the `x-api-key` header.
#[must_use]
pub fn api_key_credentials(key: &ApiKey) -> Credentials {
    Credentials::ApiKey(Secret::new(key.expose_secret()))
}

/// The Messages endpoint under `base_url`.
fn messages_url(base_url: &Url) -> Result<Url, ClientError> {
    let mut url = base_url.clone();
    url.path_segments_mut()
        .map_err(|()| ClientError::InvalidBaseUrl {
            reason: "it cannot have a path".to_owned(),
        })?
        .pop_if_empty()
        .extend(MESSAGES_PATH.split('/'));
    Ok(url)
}

/// A header value holding a secret, marked so `Debug` hides it.
fn sensitive(value: &str, what: &str) -> Result<HeaderValue, ProviderError> {
    let mut value = HeaderValue::from_str(value)
        .map_err(|_| invalid_request(format!("{what} is not a valid header value")))?;
    value.set_sensitive(true);
    Ok(value)
}

/// A request this client refused to send.
fn invalid_request(message: String) -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail::new(message))
}

#[cfg(test)]
mod tests {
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
    fn base_urls_keep_their_path_prefix() {
        let client = AnthropicClient::new().expect("client builds");
        for (base, expected) in [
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
                matches!(error, ClientError::InvalidBaseUrl { .. }),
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
        assert_eq!(dialect.extras_key(&client.info().id), PROVIDER);
    }
}

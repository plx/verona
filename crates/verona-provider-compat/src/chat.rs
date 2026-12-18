//! OpenAI-compatible streaming Chat Completions with function tools (#157).
//!
//! The adapter keeps deployment settings outside the semantic request. Each
//! registration uses its provider name for role selection, limits and extras.
//! Only text and function calls are assumed portable across deployments.

mod decode;
pub mod local;
mod lower;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, pin::pin, time::Duration};

use futures::{
    StreamExt, TryStreamExt,
    future::{self, Either},
    stream,
};
use reqwest::{
    Url,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use serde_json::Value;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
        WireDialect,
    },
    error::{ErrorDetail, LowerError, ProviderError},
    http::{HttpClient, HttpConfig, HttpError},
    ratelimit::TokenBudget,
    request::CanonicalRequest,
    sse::decoded_stream,
};
use verona_types::ModelId;

/// Invalid host configuration. Error messages never contain endpoint or header values.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Each registration needs its own nonempty provider name.
    #[error("invalid Chat Completions provider name")]
    Provider,
    /// The root must be an HTTP(S) URL without user information, query or fragment.
    #[error("invalid Chat Completions API root")]
    Endpoint,
    /// Duplicate, malformed or transport-controlled header.
    #[error("invalid or reserved Chat Completions header")]
    Header,
    /// Failed to construct the shared HTTP client.
    #[error("cannot initialize the Chat Completions HTTP client")]
    Http(#[source] HttpError),
}

/// A configured Chat Completions endpoint. Clones share the connection pool.
#[derive(Debug, Clone)]
pub struct ChatClient {
    provider: String,
    http: HttpClient,
    endpoint: Url,
    headers: HeaderMap,
    local: Option<local::LocalServer>,
}

impl ChatClient {
    /// Append `chat/completions` to an API root such as `https://example.org/v1`.
    ///
    /// # Errors
    /// Rejects invalid provider IDs or URLs and HTTP initialization errors.
    pub fn new(provider: &str, base_url: &str) -> Result<Self, ClientError> {
        let http = HttpClient::new(HttpConfig::default()).map_err(ClientError::Http)?;
        Self::with_http(provider, base_url, http)
    }

    /// Use a shared transport, for example to set a common request budget.
    ///
    /// # Errors
    /// Rejects empty or malformed provider names and non-HTTP(S) API roots,
    /// including those with embedded credentials, a query or a fragment.
    pub fn with_http(
        provider: &str,
        base_url: &str,
        http: HttpClient,
    ) -> Result<Self, ClientError> {
        if provider.is_empty()
            || !provider
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(ClientError::Provider);
        }
        let mut endpoint = Url::parse(base_url).map_err(|_| ClientError::Endpoint)?;
        if !matches!(endpoint.scheme(), "https" | "http")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(ClientError::Endpoint);
        }
        endpoint
            .path_segments_mut()
            .map_err(|()| ClientError::Endpoint)?
            .pop_if_empty()
            .extend(["chat", "completions"]);
        Ok(Self {
            provider: provider.to_owned(),
            http,
            endpoint,
            headers: HeaderMap::new(),
            local: None,
        })
    }

    /// Add host-provided deployment headers such as a project or application name.
    /// Supply bearer credentials through the invocation's `Credentials`.
    ///
    /// # Errors
    /// Rejects duplicate names, invalid HTTP values and fields reserved for
    /// routing, authentication, request framing or content negotiation.
    pub fn with_headers(mut self, values: &BTreeMap<String, String>) -> Result<Self, ClientError> {
        for (key, value) in values {
            let name = HeaderName::from_bytes(key.as_bytes()).map_err(|_| ClientError::Header)?;
            if matches!(
                name.as_str(),
                "authorization"
                    | "proxy-authorization"
                    | "cookie"
                    | "connection"
                    | "upgrade"
                    | "host"
                    | "transfer-encoding"
                    | "content-length"
                    | "content-type"
                    | "content-encoding"
                    | "accept"
                    | "accept-encoding"
                    | "expect"
                    | "trailer"
                    | "te"
            ) || self.headers.contains_key(&name)
            {
                return Err(ClientError::Header);
            }
            let mut value = HeaderValue::from_str(value).map_err(|_| ClientError::Header)?;
            value.set_sensitive(true);
            self.headers
                .try_insert(name, value)
                .map_err(|_| ClientError::Header)?;
        }
        Ok(self)
    }

    fn request(
        &self,
        input: &LoweredRequest,
        credentials: &Credentials,
    ) -> Result<reqwest::Request, ProviderError> {
        let invalid = || {
            ProviderError::InvalidRequest(ErrorDetail::new(
                "invalid Chat Completions transport input",
            ))
        };
        if input.adapter != self.info() || !input.headers.is_empty() {
            return Err(invalid());
        }
        let mut headers = self.headers.clone();
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Credentials::ApiKey(key) | Credentials::BearerToken(key) = credentials {
            if key.expose().trim().is_empty() {
                return Err(invalid());
            }
            let mut value = HeaderValue::from_str(&format!("Bearer {}", key.expose()))
                .map_err(|_| invalid())?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        self.http
            .post(self.endpoint.clone())
            .headers(headers)
            .body(input.body.clone())
            .build()
            .map_err(|_| invalid())
    }
}

impl ProviderAdapter for ChatClient {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new(
            &self.provider,
            self.local
                .map_or("chat-completions-v1", local::LocalServer::version),
        )
    }
    fn capabilities(&self, _: &ModelId) -> Capabilities {
        Capabilities::default()
    }
    fn dialect(&self, _: &ModelId) -> WireDialect {
        WireDialect::ChatCompletions
    }
    fn deployment_scope(&self) -> Option<Vec<&[u8]>> {
        let mut scope = vec![self.endpoint.as_str().as_bytes()];
        let mut fields: Vec<_> = self.headers.iter().collect();
        fields.sort_unstable_by_key(|(name, _)| name.as_str());
        for (name, value) in fields {
            scope.extend([name.as_str().as_bytes(), value.as_bytes()]);
        }
        Some(scope)
    }
    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        lower::request(request, self.info(), self.local)
    }
    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        let prepared = self.request(&request, &credentials);
        let budget = TokenBudget::for_request(&request);
        let provider = self.provider.clone();
        let local = self.local;
        let http = self.http.clone();
        let open = async move {
            let response = {
                let pending = pin!(http.execute_model(prepared?, &provider, credentials, budget));
                match future::select(pin!(cancel.cancelled()), pending).await {
                    Either::Left(_) => return Err(ProviderError::Cancelled),
                    Either::Right((result, _)) => result.map_err(http_error)?,
                }
            };
            let decoder = decode::Decoder::new(response.request_id().map(str::to_owned), local);
            Ok(decoded_stream(
                decoder,
                response.into_byte_stream().map_err(http_error),
                cancel,
            ))
        };
        stream::once(open).try_flatten().boxed()
    }
}

// `HttpError`'s own text can quote the request URL, so never include it.
fn http_error(error: HttpError) -> ProviderError {
    let detail = ErrorDetail {
        request_id: error.request_id().map(str::to_owned),
        ..ErrorDetail::new("Chat Completions request failed")
    };
    match error {
        HttpError::Admission(error) => ProviderError::Admission(error),
        HttpError::Status(status) => {
            let body = serde_json::from_str::<Value>(&status.body).unwrap_or_default();
            classify(
                &body["error"],
                Some(status.status.as_u16()),
                status.request_id,
                status.retry_after,
            )
        }
        HttpError::Config(_) | HttpError::Request(_) => ProviderError::InvalidRequest(detail),
        _ => ProviderError::Network(detail),
    }
}

/// Classify a provider's `error` object from a rejected request
/// (`http_status` is set) or from an error frame in the stream (it is not).
///
/// A compatible service can echo private inputs in a diagnostic. Keep only
/// the status, request ID, retry hint and recognized error codes.
fn classify(
    error: &Value,
    http_status: Option<u16>,
    request_id: Option<String>,
    retry_after: Option<Duration>,
) -> ProviderError {
    let code = error["code"]
        .as_str()
        .or_else(|| error["type"].as_str())
        .filter(|code| {
            matches!(
                *code,
                "context_length_exceeded" | "insufficient_quota" | "billing_hard_limit_reached"
            )
        });
    let detail = ErrorDetail {
        status: http_status,
        code: code.map(str::to_owned),
        request_id,
        ..ErrorDetail::new(if http_status.is_some() {
            "Chat Completions request failed"
        } else {
            "Chat Completions stream failed"
        })
    };
    match (http_status, code) {
        (Some(401 | 403), _) => ProviderError::Auth(detail),
        (_, Some("insufficient_quota" | "billing_hard_limit_reached")) => {
            ProviderError::InvalidRequest(detail)
        }
        (_, Some("context_length_exceeded")) => ProviderError::ContextTooLong(detail),
        // A stream error frame without a recognized code.
        (None, _) => ProviderError::Server(detail),
        // A rejected request without a recognized code falls back to its status.
        (Some(status), _) => match status {
            429 => ProviderError::RateLimited {
                detail,
                retry_after,
            },
            503 | 529 => ProviderError::Overloaded {
                detail,
                retry_after,
            },
            408 => ProviderError::Network(detail),
            409 | 500..=599 => ProviderError::Server(detail),
            _ => ProviderError::InvalidRequest(detail),
        },
    }
}

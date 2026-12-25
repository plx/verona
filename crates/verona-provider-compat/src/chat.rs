//! OpenAI-compatible streaming Chat Completions with function tools (#157).
//!
//! The adapter keeps deployment settings outside the semantic request. Each
//! registration uses its provider name for role selection, limits and extras.
//! Only text and function calls are assumed portable across deployments.
//!
//! # Errors
//!
//! A rejected request and an error frame in the stream name their failure in
//! `error.code`, or in `error.type` when there is no code. The adapter knows
//! the codes that OpenAI documents and compatible servers copy:
//!
//! - `insufficient_quota` and `billing_hard_limit_reached` are
//!   [`InvalidRequest`](ProviderError::InvalidRequest), because waiting
//!   cannot repair a 429 for a spent quota.
//! - `context_length_exceeded` is
//!   [`ContextTooLong`](ProviderError::ContextTooLong).
//!
//! A 401 or 403 is [`Auth`](ProviderError::Auth) even with one of these
//! codes. Any other rejected request takes the
//! [shared default](verona_provider::error#status-mapping) for its status,
//! and any other error frame is [`Server`](ProviderError::Server).

mod decode;
pub mod local;
mod lower;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, pin::pin};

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
    http::{CredentialHeader, HttpClient, HttpConfig, HttpError, HttpStatusError},
    ratelimit::{QuotaScope, TokenBudget},
    request::CanonicalRequest,
    sse::decoded_stream,
};
use verona_types::{
    AdapterId, InvalidEndpoint, ModelId, ProviderRequestId,
    endpoint::{ApiRoot, IntoEndpoint},
    error::ErrorChain,
};

/// Invalid host configuration. Error messages never contain endpoint or header values.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Each registration needs its own nonempty provider name.
    #[error("invalid Chat Completions provider name")]
    Provider,
    /// The root must be an HTTP(S) URL without user information, query or fragment.
    #[error("invalid Chat Completions API root")]
    Endpoint(#[from] InvalidEndpoint),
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
    provider: AdapterId,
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
    pub fn new(
        provider: impl Into<AdapterId>,
        base_url: impl IntoEndpoint<ApiRoot>,
    ) -> Result<Self, ClientError> {
        let http = HttpClient::new(HttpConfig::default()).map_err(ClientError::Http)?;
        Self::with_http(provider, base_url, http)
    }

    /// Use a shared transport, for example to set a common request budget.
    ///
    /// # Errors
    /// Rejects empty or malformed provider names and non-HTTP(S) API roots,
    /// including those with embedded credentials, a query or a fragment.
    pub fn with_http(
        provider: impl Into<AdapterId>,
        base_url: impl IntoEndpoint<ApiRoot>,
        http: HttpClient,
    ) -> Result<Self, ClientError> {
        let provider = provider.into();
        if provider.as_str().is_empty()
            || !provider
                .as_str()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(ClientError::Provider);
        }
        let endpoint = base_url
            .into_endpoint()?
            .append(["chat", "completions"])?
            .into_url();
        Ok(Self {
            provider,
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
            #[expect(
                clippy::map_err_ignore,
                reason = "http's error says only that the name is invalid"
            )]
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
            #[expect(
                clippy::map_err_ignore,
                reason = "http's error says only that the value is invalid"
            )]
            let mut value = HeaderValue::from_str(value).map_err(|_| ClientError::Header)?;
            value.set_sensitive(true);
            #[expect(
                clippy::map_err_ignore,
                reason = "http's error says only that a map cannot hold more headers"
            )]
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
            let value = CredentialHeader::Bearer.build(key).map_err(|error| {
                ProviderError::InvalidRequest(ErrorDetail::new(format!(
                    "the Chat Completions credential is not a valid header value: {}",
                    ErrorChain::new(&error)
                )))
            })?;
            headers.insert(AUTHORIZATION, value);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "every part was checked before, and reqwest's error can quote the endpoint"
        )]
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
            self.provider.clone(),
            self.local
                .map_or("chat-completions-v1", local::LocalServer::version),
        )
    }
    fn capabilities(&self, _: &ModelId) -> Capabilities {
        Capabilities::default()
    }
    fn uses_inline_media_types(&self) -> bool {
        true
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
        let quota = QuotaScope::for_adapter(&self.provider);
        let local = self.local;
        let http = self.http.clone();
        let open = async move {
            let response = {
                let pending = pin!(http.execute_model(prepared?, quota, credentials, budget));
                match future::select(pin!(cancel.cancelled()), pending).await {
                    Either::Left(_) => return Err(ProviderError::Cancelled),
                    Either::Right((result, _)) => result.map_err(http_error)?,
                }
            };
            let decoder = decode::Decoder::new(response.request_id().cloned(), local);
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
    ProviderError::from_http(
        error,
        |response| {
            let body = serde_json::from_str::<Value>(&response.body).unwrap_or_default();
            classify(&body["error"], Some(response), response.request_id.clone())
        },
        |_| "Chat Completions request failed",
    )
}

/// Classify a provider's `error` object from a rejected request (`response`
/// is set) or from an error frame in the stream (it is not). See the
/// [module docs](self#errors) for the mapping.
///
/// A compatible service can echo private inputs in a diagnostic. Keep only
/// the status, request ID, retry hint and recognized error codes.
fn classify(
    error: &Value,
    response: Option<&HttpStatusError>,
    request_id: Option<ProviderRequestId>,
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
    let status = response.map(|response| response.status.as_u16());
    let detail = ErrorDetail {
        status,
        code: code.map(str::to_owned),
        request_id,
        ..ErrorDetail::new(if response.is_some() {
            "Chat Completions request failed"
        } else {
            "Chat Completions stream failed"
        })
    };
    match (code, response) {
        _ if matches!(status, Some(401 | 403)) => ProviderError::Auth(detail),
        (Some("insufficient_quota" | "billing_hard_limit_reached"), _) => {
            ProviderError::InvalidRequest(detail)
        }
        (Some("context_length_exceeded"), _) => ProviderError::ContextTooLong(detail),
        (_, Some(response)) => ProviderError::from_status(
            response.status,
            detail,
            response.retry_after,
            response.should_retry,
        ),
        (_, None) => ProviderError::Server {
            detail,
            should_retry: None,
        },
    }
}

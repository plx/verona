//! Authenticated, cancellable HTTP transport for the Responses API (#196).

use std::{fmt, pin::pin, sync::Arc};
use verona_catalog::model::Catalog;

use futures::{
    StreamExt, TryStreamExt,
    future::{self, Either},
    stream,
};
use reqwest::Url;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
// jscpd:ignore-start compat's chat.rs imports the same items, and imports cannot be shared, #731
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
        WireDialect,
    },
    error::{ErrorDetail, LowerError, ProviderError},
    http::{CredentialHeader, CredentialHeaderError, HttpClient, HttpConfig, HttpError},
    request::CanonicalRequest,
};
use verona_types::ModelId;
// jscpd:ignore-end
use verona_provider::ratelimit::{QuotaScope, TokenBudget};
use verona_types::{
    InvalidEndpoint,
    endpoint::{ApiRoot, IntoEndpoint},
};

use crate::{error::map_http_error, lower, stream::StreamDecoder};

/// Default API root, including its version component.
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// An invalid API endpoint, organization/project header, or HTTP client setup.
#[derive(Debug, Error)]
pub enum ClientError {
    /// The bundled model capability data could not be loaded.
    #[error("invalid bundled model catalog: {0}")]
    Catalog(String),
    /// Expected an HTTP(S) API root without credentials, query, or fragment.
    #[error("invalid OpenAI API base URL")]
    InvalidBaseUrl(#[from] InvalidEndpoint),
    /// An organization or project identifier was empty or invalid for HTTP.
    #[error("invalid OpenAI {0} identifier")]
    InvalidIdentifier(&'static str),
    /// The shared transport could not be initialized.
    #[error(transparent)]
    Http(#[from] HttpError),
}

/// OpenAI Responses adapter. Clones share the HTTP connection pool. The
/// caller supplies credentials for each invocation.
#[derive(Clone)]
pub struct OpenAiClient {
    transport: ResponsesTransport,
    catalog: Arc<Catalog>,
}

// Summarize the catalog, whose own `Debug` lists every model (#975).
impl fmt::Debug for OpenAiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { transport, catalog } = self;
        f.debug_struct("OpenAiClient")
            .field("transport", transport)
            .field("catalog_models", &catalog.len())
            .field("catalog_snapshot_date", &catalog.snapshot_date())
            .finish_non_exhaustive()
    }
}

/// Pooled, cancellable HTTP and SSE for a Responses deployment (#221).
/// Account selectors are private to the built-in OpenAI client.
#[derive(Clone, Debug)]
pub struct ResponsesTransport {
    http: HttpClient,
    adapter: AdapterInfo,
    endpoint: Url,
    organization: Option<HeaderValue>,
    project: Option<HeaderValue>,
}

impl OpenAiClient {
    /// Create a client for the default API root.
    ///
    /// # Errors
    ///
    /// Returns an error when HTTP or bundled capability configuration fails.
    pub fn new() -> Result<Self, ClientError> {
        Self::with_http(HttpClient::new(HttpConfig::default())?)
    }

    /// Use a shared HTTP client for connection pooling and timeout settings.
    ///
    /// # Errors
    ///
    /// Returns an error if the built-in endpoint or capability catalog is invalid.
    pub fn with_http(http: HttpClient) -> Result<Self, ClientError> {
        Ok(Self {
            transport: ResponsesTransport::new(http, DEFAULT_BASE_URL, lower::adapter_info())?,
            catalog: lower::bundled_catalog().map_err(ClientError::Catalog)?,
        })
    }

    /// Use an alternative model catalog for capability reporting and lowering.
    #[must_use]
    pub fn with_catalog(mut self, catalog: Arc<Catalog>) -> Self {
        self.catalog = catalog;
        self
    }

    /// Set the API root. For example, `https://example.test/proxy/v1` sends
    /// requests to `/proxy/v1/responses`.
    ///
    /// # Errors
    ///
    /// Rejects non-HTTP(S) URLs, embedded credentials, queries and fragments.
    pub fn with_base_url(mut self, base: impl IntoEndpoint<ApiRoot>) -> Result<Self, ClientError> {
        self.transport.endpoint = endpoint(base)?;
        Ok(self)
    }

    /// Set the organization billed for this client’s requests.
    ///
    /// # Errors
    ///
    /// Rejects empty or invalid HTTP header values.
    pub fn with_organization(mut self, id: &str) -> Result<Self, ClientError> {
        self.transport.organization = Some(identifier(id, "organization")?);
        Ok(self)
    }

    /// Restrict requests to a project.
    ///
    /// # Errors
    ///
    /// Rejects empty or invalid HTTP header values.
    pub fn with_project(mut self, id: &str) -> Result<Self, ClientError> {
        self.transport.project = Some(identifier(id, "project")?);
        Ok(self)
    }

    /// Build the HTTP request without sending it. Only runtime credentials and
    /// client settings can supply authorization and account headers.
    ///
    /// # Errors
    ///
    /// Rejects non-Responses input, invalid headers or malformed credentials.
    pub fn build_request(
        &self,
        request: &LoweredRequest,
        credentials: &Credentials,
    ) -> Result<reqwest::Request, ProviderError> {
        self.transport.build_request(request, credentials)
    }
}

impl ResponsesTransport {
    /// Bind an HTTP pool to an API root and adapter identity.
    ///
    /// # Errors
    /// Rejects invalid API roots, embedded credentials, queries and fragments.
    pub fn new(
        http: HttpClient,
        base: impl IntoEndpoint<ApiRoot>,
        adapter: AdapterInfo,
    ) -> Result<Self, ClientError> {
        Ok(Self {
            http,
            adapter,
            endpoint: endpoint(base)?,
            organization: None,
            project: None,
        })
    }

    /// The provider name and adapter revision required by this deployment.
    #[must_use]
    pub const fn info(&self) -> &AdapterInfo {
        &self.adapter
    }

    /// Deployment identity for registration fingerprints. Excludes credentials.
    #[must_use]
    pub fn deployment_scope(&self) -> Vec<&[u8]> {
        vec![
            self.endpoint.as_str().as_bytes(),
            self.organization
                .as_ref()
                .map_or(&[], HeaderValue::as_bytes),
            self.project.as_ref().map_or(&[], HeaderValue::as_bytes),
        ]
    }

    /// Build the HTTP request without sending it. Only runtime credentials and
    /// client settings can supply authorization and account headers.
    ///
    /// # Errors
    ///
    /// Rejects non-Responses input, invalid headers or malformed credentials.
    pub fn build_request(
        &self,
        request: &LoweredRequest,
        credentials: &Credentials,
    ) -> Result<reqwest::Request, ProviderError> {
        if request.adapter != self.adapter {
            return Err(invalid("unexpected Responses adapter identity"));
        }
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        for (name, value) in &request.headers {
            if self.adapter != lower::adapter_info() || !name.eq_ignore_ascii_case("openai-beta") {
                return Err(invalid("unsupported frozen Responses header"));
            }
            #[expect(
                clippy::map_err_ignore,
                reason = "http's error says only that the value is invalid"
            )]
            headers.append(
                "openai-beta",
                HeaderValue::from_str(value).map_err(|_| invalid("invalid OpenAI-Beta header"))?,
            );
        }
        if let Some(org) = &self.organization {
            headers.insert("openai-organization", org.clone());
        }
        if let Some(project) = &self.project {
            headers.insert("openai-project", project.clone());
        }
        if let Credentials::ApiKey(secret) | Credentials::BearerToken(secret) = credentials {
            let auth = CredentialHeader::Bearer
                .build(secret)
                .map_err(|error| match error {
                    CredentialHeaderError::Blank => invalid("empty bearer credential"),
                    CredentialHeaderError::Invalid(_) => invalid("invalid bearer credential"),
                })?;
            headers.insert(AUTHORIZATION, auth);
        }
        self.http
            .post(self.endpoint.clone())
            .headers(headers)
            .body(request.body.clone())
            .build()
            .map_err(|e| map_http_error(HttpError::Request(e)))
    }

    /// Submit once with the registered provider's rate limits and decode its SSE.
    pub fn stream(
        &self,
        request: &LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        let budget = TokenBudget::for_request(request);
        let prepared = self.build_request(request, &credentials);
        let http = self.http.clone();
        let adapter = self.adapter.id.clone();
        let open = async move {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let response = {
                let quota = QuotaScope::for_adapter(&adapter);
                let send = pin!(http.execute_model(prepared?, quota, credentials, budget));
                let cancelled = pin!(cancel.cancelled());
                match future::select(cancelled, send).await {
                    Either::Left(_) => return Err(ProviderError::Cancelled),
                    Either::Right((response, _)) => response.map_err(map_http_error)?,
                }
            };
            let decoder = StreamDecoder::new()
                .with_provider(&adapter)
                .with_request_id(response.request_id().cloned());
            let chunks = response.into_byte_stream().map_err(map_http_error);
            Ok(decoder.into_stream(chunks, cancel))
        };
        stream::once(open).try_flatten().boxed()
    }
}

fn endpoint(base: impl IntoEndpoint<ApiRoot>) -> Result<Url, ClientError> {
    Ok(base.into_endpoint()?.append(["responses"])?.into_url())
}

fn identifier(value: &str, field: &'static str) -> Result<HeaderValue, ClientError> {
    if value.trim().is_empty() {
        return Err(ClientError::InvalidIdentifier(field));
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "http's error says only that the value is invalid"
    )]
    let mut header =
        HeaderValue::from_str(value).map_err(|_| ClientError::InvalidIdentifier(field))?;
    header.set_sensitive(true);
    Ok(header)
}

fn invalid(reason: &'static str) -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail::new(reason))
}

impl ProviderAdapter for OpenAiClient {
    fn deployment_scope(&self) -> Option<Vec<&[u8]>> {
        Some(self.transport.deployment_scope())
    }

    fn info(&self) -> AdapterInfo {
        lower::adapter_info()
    }
    fn dialect(&self, _model: &ModelId) -> WireDialect {
        WireDialect::Responses
    }
    fn capabilities(&self, model: &ModelId) -> Capabilities {
        lower::model_capabilities(&self.catalog, model)
    }
    fn uses_inline_media_types(&self) -> bool {
        true
    }
    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        lower::lower_with_catalog(request, &self.catalog).map_err(Into::into)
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

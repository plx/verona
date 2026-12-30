//! Claude Messages over Amazon Bedrock's streaming runtime (#222).
//!
//! Enable the `bedrock` Cargo feature. The AWS SDK owns credential discovery,
//! request signing, HTTP and event-stream framing. The adapter prepares the
//! exact request bytes before dispatch and lets Verona own all retries.
//!
//! ```no_run
//! use futures::StreamExt;
//! use tokio_util::sync::CancellationToken;
//! use verona_content::item::{Item, Role};
//! use verona_provider::{
//!     adapter::{Credentials, ProviderAdapter},
//!     request::{CanonicalRequest, RequestItem},
//! };
//! use verona_provider_cloud::bedrock::Bedrock;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let client = Bedrock::load().await;
//! let mut request = CanonicalRequest::new("us.anthropic.claude-sonnet-4-6");
//! request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hello")));
//! let prepared = client.lower(&request)?;
//! let mut response = client.stream(prepared, Credentials::None, CancellationToken::new());
//! while let Some(event) = response.next().await {
//!     let event = event?;
//!     // Forward the canonical event to the caller.
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Errors
//!
//! The name of a service exception decides first, from the response or from
//! the stream:
//!
//! | Exception | [`ProviderError`] |
//! | --- | --- |
//! | `AccessDeniedException`, `UnrecognizedClientException`, `ExpiredTokenException` | [`Auth`](ProviderError::Auth) |
//! | `ModelNotReadyException`, `ServiceUnavailableException` | [`Overloaded`](ProviderError::Overloaded) |
//! | `ThrottlingException`, `ServiceQuotaExceededException` | [`RateLimited`](ProviderError::RateLimited) |
//! | `ModelTimeoutException` | [`Network`](ProviderError::Network) |
//! | `ValidationException` saying that the prompt is too long | [`ContextTooLong`](ProviderError::ContextTooLong) |
//! | any other `ValidationException` | [`InvalidRequest`](ProviderError::InvalidRequest) |
//! | `ModelErrorException`, `ModelStreamErrorException` | [`Server`](ProviderError::Server), because the model failed and not the request, although both use status 424 |
//!
//! Any other error response takes the
//! [shared default](verona_provider::error#status-mapping) for its status,
//! and any other error in the stream is [`Server`](ProviderError::Server). A
//! request that the SDK could not sign is [`Auth`](ProviderError::Auth). A
//! timeout or a failed connection is [`Network`](ProviderError::Network).
//!
//! `RateLimited` and `Overloaded` carry the delay that the response names.
//! `x-amz-retry-after`, a whole number of milliseconds, wins. The AWS SDK
//! reads no other header for this. Without a valid one, the adapter reads
//! the headers that
//! [`parse_retry_after`](verona_provider::http::parse_retry_after) does and
//! measures a date against its clock ([`Bedrock::with_clock`]). It reports
//! the delay as sent and leaves any limit to the caller's retry policy.

mod error;
mod messages;

use std::{fmt, sync::Arc};

use aws_sdk_bedrockruntime::{
    Client, Config, config::retry::RetryConfig, operation::RequestId, primitives::Blob,
    types::ResponseStream,
};
use futures::{StreamExt, stream};
use tokio_util::sync::CancellationToken;
use verona_catalog::{bedrock::claude, model::Catalog};
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
        WireDialect,
    },
    error::{ErrorDetail, LowerError, ProviderError},
    request::CanonicalRequest,
};
use verona_provider_anthropic::{lower, stream::StreamDecoder};
use verona_types::{
    ModelId, ProviderRequestId,
    time::{Clock, SystemClock},
};

/// A Bedrock runtime client for Anthropic Messages requests.
///
/// Supply `Credentials::None` at dispatch. The SDK signs with its own
/// credentials. Registration cooldowns stay local because a credential
/// chain may change accounts without changing the configured endpoint.
#[derive(Clone)]
pub struct Bedrock {
    client: Client,
    clock: Arc<dyn Clock>,
    catalog: Arc<Catalog>,
}

impl fmt::Debug for Bedrock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Bedrock").finish_non_exhaustive()
    }
}

impl Bedrock {
    /// Load the AWS SDK's default region and credential provider chains.
    pub async fn load() -> Self {
        let shared = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
        Self::from_config(&Config::new(&shared))
    }

    /// Use an existing SDK configuration, overriding SDK retries to ensure
    /// each Verona dispatch corresponds to at most one inference request.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        let config = config
            .to_builder()
            .behavior_version_latest()
            .retry_config(RetryConfig::disabled())
            .build();
        Self {
            client: Client::from_conf(config),
            clock: Arc::new(SystemClock),
            catalog: lower::bundled_catalog(),
        }
    }

    /// Read which models accept image input from `catalog` instead of the
    /// bundled snapshot. [`capabilities`](ProviderAdapter::capabilities)
    /// reports it and [`lower`](ProviderAdapter::lower) enforces it. A catalog
    /// cannot add a model here, because [`claude`] decides which ones this
    /// adapter serves.
    ///
    /// A host that registers this transport binds it with
    /// `RoleProviders::bind_catalog`, as `HeadlessProviders::load` does for the
    /// built-in providers, so that a resumed session gets the catalog it
    /// recorded.
    #[must_use]
    pub fn with_catalog(mut self, catalog: Arc<Catalog>) -> Self {
        self.catalog = catalog;
        self
    }

    /// Reads the wall-clock time from `clock` instead of the system's. The
    /// adapter measures a `retry-after` date against it.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    async fn open(
        self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if !matches!(credentials, Credentials::None) {
            return Err(ProviderError::Auth(ErrorDetail::new(
                "use the AWS SDK credential chain for Bedrock",
            )));
        }
        if request.adapter != self.info()
            || claude(request.model.as_str()).is_none_or(|m| m.deployment != request.model.as_str())
            || !request.headers.is_empty()
        {
            return Err(ProviderError::InvalidRequest(ErrorDetail::new(
                "expected a prepared Bedrock Messages request",
            )));
        }
        let send = self
            .client
            .invoke_model_with_response_stream()
            .model_id(request.model.as_str())
            .content_type("application/json")
            .accept("application/json")
            .body(Blob::new(request.body.to_vec()))
            .send();
        let output = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(ProviderError::Cancelled),
            output = send => output.map_err(|e| error::opening(&e, self.clock.now()))?,
        };
        let request_id = output.request_id().map(ProviderRequestId::from);
        let decoder = StreamDecoder::new().with_request_id(request_id.clone());
        let chunks = stream::try_unfold(
            (output.body, request_id),
            |(mut body, request_id)| async move {
                let event = body
                    .recv()
                    .await
                    .map_err(|e| error::reading(&e, request_id.clone()))?;
                let Some(event) = event else {
                    return Ok(None);
                };
                let id = request_id.as_ref();
                let ResponseStream::Chunk(chunk) = event else {
                    return Err(error::malformed(id));
                };
                let bytes = chunk.bytes().ok_or_else(|| error::malformed(id))?;
                let data = messages::frame(bytes.as_ref(), id)?;
                Ok(Some((data, (body, request_id))))
            },
        );
        Ok(decoder.into_stream(chunks, cancel))
    }
}

impl ProviderAdapter for Bedrock {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new("bedrock", format!("2-messages-{}", lower::ADAPTER_VERSION))
    }

    fn capabilities(&self, model: &ModelId) -> Capabilities {
        messages::capabilities(&self.catalog, model)
    }

    fn dialect(&self, _model: &ModelId) -> WireDialect {
        WireDialect::Messages
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        messages::prepare(self.info(), &self.catalog, request)
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        stream::once(self.clone().open(request, credentials, cancel))
            .flat_map(|opened| opened.unwrap_or_else(|e| stream::iter([Err(e)]).boxed()))
            .boxed()
    }
}

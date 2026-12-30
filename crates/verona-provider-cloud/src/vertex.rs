//! Claude Messages and Gemini `GenerateContent` over Vertex AI (#223, #789).
//!
//! Enable the `vertex` feature, configure a [`GcpProject`] and a
//! [`Location`], and use
//! [Application Default Credentials](https://cloud.google.com/docs/authentication/application-default-credentials).
//! The Google SDK supplies fresh authorization at dispatch. Pass
//! [`Credentials::None`]. The transport sends one inference request at most.
//!
//! ```no_run
//! use futures::TryStreamExt;
//! use tokio_util::sync::CancellationToken;
//! use verona_content::item::{Item, Role};
//! use verona_provider::{
//!     adapter::{Credentials, ProviderAdapter},
//!     request::{CanonicalRequest, RequestItem},
//! };
//! use verona_provider_cloud::vertex::{GcpProject, Location, Vertex};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let project = GcpProject::new("example-project")?;
//! let vertex = Vertex::new(&project, &Location::new("global")?)?;
//! let mut request = CanonicalRequest::new("gemini-2.5-flash");
//! request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hello")));
//! let prepared = vertex.lower(&request)?;
//! let mut events = vertex.stream(prepared, Credentials::None, CancellationToken::new());
//! while let Some(event) = events.try_next().await? {
//!     // Forward the canonical event.
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Errors
//!
//! A rejected request with status 400 whose message says that the prompt is
//! too long, or that the input tokens exceed the limit, is
//! [`ContextTooLong`](ProviderError::ContextTooLong). Any other status takes
//! the [shared default](verona_provider::error#status-mapping). A 413 has no
//! meaning of its own: Google's
//! [error reference](https://docs.cloud.google.com/vertex-ai/generative-ai/docs/model-reference/api-errors)
//! does not list it. An error inside a stream maps as the publisher's own
//! adapter maps it.

mod endpoint;
mod protocol;
#[cfg(test)]
mod tests;

use std::{fmt, sync::Arc, time::Duration};

use endpoint::Publisher;
pub use endpoint::{GcpProject, Location};
use futures::{StreamExt, TryStreamExt, stream};
use google_cloud_auth::credentials::{
    Builder, CacheableResource, Credentials as GoogleCredentials,
};
use google_cloud_auth::errors::CredentialsError;
use http::{Extensions, HeaderMap, header::AUTHORIZATION};
use tokio_util::sync::CancellationToken;
use url::Url;
use verona_catalog::model::Catalog;
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
        WireDialect,
    },
    error::{ErrorDetail, LowerError, ProviderError},
    http::{HttpClient, HttpConfig},
    ratelimit::{QuotaScope, TokenBudget},
    request::CanonicalRequest,
};
use verona_provider_anthropic::{client::AnthropicClient, lower, stream::StreamDecoder};
use verona_provider_compat::gemini;
use verona_types::ModelId;

/// Configuration errors never include credential material or input URLs.
#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum ClientError {
    /// The project is not a Google Cloud project ID or project number.
    #[error("expected a Google Cloud project ID or project number")]
    Project,
    /// The location is not a Vertex location name.
    #[error("expected a Vertex location such as global, us or us-central1")]
    Location,
    /// The SDK could not load Application Default Credentials.
    #[error("failed to load Google Application Default Credentials")]
    Credentials,
    /// Initialization of the shared HTTP transport failed.
    #[error("failed to configure Vertex HTTP transport")]
    Transport,
}

/// A project and location on the public Google Cloud service.
///
/// Select Claude or Gemini with a publisher model ID, without a URL prefix.
/// Credential refresh belongs to the Google SDK. Account identity can change,
/// so cooldowns stay local to the live registration.
#[derive(Clone)]
pub struct Vertex {
    root: Url,
    credentials: GoogleCredentials,
    http: HttpClient,
    quota: QuotaScope,
    catalog: Arc<Catalog>,
}

impl fmt::Debug for Vertex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vertex").finish_non_exhaustive()
    }
}

fn auth() -> ProviderError {
    ProviderError::Auth(ErrorDetail::new("Vertex requires Google Cloud credentials"))
}

/// Keeps only whether a retry can help, since the SDK's error can quote the
/// credentials.
fn credentials_failed(error: &CredentialsError) -> ProviderError {
    if error.is_transient() {
        ProviderError::Network {
            detail: ErrorDetail::new("Vertex credential service unavailable"),
            should_retry: None,
        }
    } else {
        auth()
    }
}

impl Vertex {
    /// Load Application Default Credentials for a Google Cloud project.
    ///
    /// The project and location have distinct types, so they cannot be
    /// swapped:
    ///
    /// ```compile_fail,E0308
    /// use verona_provider_cloud::vertex::{GcpProject, Location, Vertex};
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let project = GcpProject::new("my-project-1")?;
    /// let location = Location::new("global")?;
    /// let vertex = Vertex::new(&location, &project)?; // error: expected `&GcpProject`
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// The same code with the arguments in order compiles, so the example
    /// above fails only at the call:
    ///
    /// ```no_run
    /// use verona_provider_cloud::vertex::{GcpProject, Location, Vertex};
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let project = GcpProject::new("my-project-1")?;
    /// let location = Location::new("global")?;
    /// let vertex = Vertex::new(&project, &location)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// Rejects SDK configuration or HTTP initialization.
    pub fn new(project: &GcpProject, location: &Location) -> Result<Self, ClientError> {
        let root = endpoint::root(project, location)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the SDK's error can quote the credentials file"
        )]
        let credentials = Builder::default()
            .with_scopes(["https://www.googleapis.com/auth/cloud-platform"])
            .build()
            .map_err(|_| ClientError::Credentials)?;
        Self::build(project, root, credentials, HttpConfig::default())
    }

    /// Use an existing Google SDK credential provider and HTTP settings.
    /// The provider must supply bearer authorization for googleapis.com.
    ///
    /// # Errors
    /// Rejects HTTP configuration.
    pub fn with_credentials(
        project: &GcpProject,
        location: &Location,
        credentials: GoogleCredentials,
        config: HttpConfig,
    ) -> Result<Self, ClientError> {
        Self::build(
            project,
            endpoint::root(project, location)?,
            credentials,
            config,
        )
    }

    fn build(
        project: &GcpProject,
        root: Url,
        credentials: GoogleCredentials,
        config: HttpConfig,
    ) -> Result<Self, ClientError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "an HttpError can hold a proxy's URL with its password"
        )]
        let http = HttpClient::single_request(config).map_err(|_| ClientError::Transport)?;
        Ok(Self {
            root,
            credentials,
            http,
            quota: QuotaScope::new(format!("vertex/{project}")),
            catalog: lower::bundled_catalog(),
        })
    }

    /// Read what Claude models accept from `catalog` instead of the bundled
    /// snapshot: which of them take image and document input, and the
    /// request-wide image and PDF page limit.
    /// [`capabilities`](ProviderAdapter::capabilities) reports them and
    /// [`lower`](ProviderAdapter::lower) enforces them. Gemini models do not
    /// use the catalog.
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

    async fn authorize(&self) -> Result<HeaderMap, ProviderError> {
        if self
            .credentials
            .try_universe_domain()
            .await
            .map_err(|e| credentials_failed(&e))?
            .is_some_and(|domain| domain != "googleapis.com")
        {
            return Err(auth());
        }
        let CacheableResource::New { data, .. } = self
            .credentials
            .headers(Extensions::new())
            .await
            .map_err(|e| credentials_failed(&e))?
        else {
            // We supplied no cache tag and have no previous header to reuse.
            return Err(auth());
        };
        let mut headers = HeaderMap::new();
        let mut bearer = data.get(AUTHORIZATION).cloned().ok_or_else(auth)?;
        if bearer
            .to_str()
            .ok()
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_none_or(|s| s.trim().is_empty())
        {
            return Err(auth());
        }
        bearer.set_sensitive(true);
        headers.insert(AUTHORIZATION, bearer);
        if let Some(project) = data.get("x-goog-user-project") {
            headers.insert("x-goog-user-project", project.clone());
        }
        Ok(headers)
    }

    async fn open(
        &self,
        request: &LoweredRequest,
        credentials: Credentials,
        cancel: &CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if !matches!(credentials, Credentials::None) {
            return Err(auth());
        }
        if request.adapter != self.info() {
            return Err(protocol::invalid());
        }
        let publisher = Publisher::for_model(&request.model).ok_or_else(protocol::invalid)?;
        let url = publisher
            .url(&self.root, &request.model)
            .ok_or_else(protocol::invalid)?;
        let mut post = self
            .http
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "text/event-stream");
        match request.headers.as_slice() {
            [] => {}
            [(name, value)] if publisher == Publisher::Claude && name == "anthropic-beta" => {
                post = post.header("anthropic-beta", value);
            }
            _ => return Err(protocol::invalid()),
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "reqwest's error can quote the URL, which names the project"
        )]
        let mut post = post
            .body(request.body.clone())
            .build()
            .map_err(|_| protocol::invalid())?;
        #[expect(
            clippy::map_err_ignore,
            reason = "a timeout's error says only that it passed, as this error does"
        )]
        let headers = tokio::time::timeout(Duration::from_secs(30), self.authorize())
            .await
            .map_err(|_| ProviderError::Network {
                detail: ErrorDetail::new("Vertex authentication timed out"),
                should_retry: None,
            })??;
        post.headers_mut().extend(headers);
        let budget = match publisher {
            Publisher::Claude => TokenBudget::for_request(request),
            Publisher::Gemini => gemini::budget(request),
        };
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        let response = self
            .http
            .execute_model(post, self.quota.clone(), Credentials::None, budget)
            .await
            .map_err(protocol::http)?;
        Ok(match publisher {
            Publisher::Claude => StreamDecoder::new()
                .with_request_id(response.request_id().cloned())
                .into_stream(
                    response.into_byte_stream().map_err(protocol::http),
                    cancel.clone(),
                ),
            Publisher::Gemini => gemini::decode_response(request, response, cancel.clone()),
        })
    }
}

impl ProviderAdapter for Vertex {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new(
            "vertex",
            format!(
                "v1-messages-{}-{}",
                lower::ADAPTER_VERSION,
                gemini::LOWER_REQUEST_VERSION
            ),
        )
    }

    fn capabilities(&self, model: &ModelId) -> Capabilities {
        match Publisher::for_model(model) {
            Some(Publisher::Claude) => protocol::claude_capabilities(
                AnthropicClient::with_http(self.http.clone())
                    .with_catalog(Arc::clone(&self.catalog))
                    .capabilities(model),
            ),
            Some(Publisher::Gemini) => gemini::capabilities_for(model),
            None => Capabilities::default(),
        }
    }

    /// Messages for Claude models and Gemini for Gemini models. An ID of
    /// neither family cannot be lowered; it reports Messages.
    fn dialect(&self, model: &ModelId) -> WireDialect {
        match Publisher::for_model(model) {
            Some(Publisher::Gemini) => WireDialect::Gemini,
            Some(Publisher::Claude) | None => WireDialect::Messages,
        }
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        protocol::prepare(self.info(), &self.catalog, request)
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        let client = self.clone();
        let open = async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => Err(ProviderError::Cancelled),
                opened = client.open(&request, credentials, &cancel) => opened,
            }
        };
        stream::once(open).try_flatten().boxed()
    }
}

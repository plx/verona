//! Azure OpenAI v1 Responses over HTTPS (#224).
//!
//! One adapter targets one deployment. Use its deployment name as the
//! canonical model ID, even when the underlying model has a different name.
//! The shared OpenAI adapter prepares the body, maps errors and decodes SSE.
//!
//! ```no_run
//! use futures::StreamExt;
//! use verona_content::item::{Item, Role};
//! use verona_provider::{
//!     adapter::{CancelToken, Credentials, ProviderAdapter},
//!     request::{CanonicalRequest, RequestItem},
//! };
//! use verona_provider_cloud::azure::Azure;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let client = Azure::new("https://example.openai.azure.com", "team-chat")?
//!     .with_developer_identity()?;
//! let mut request = CanonicalRequest::new("team-chat");
//! request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hello")));
//! let prepared = client.lower(&request)?;
//! let mut events = client.stream(prepared, Credentials::None, CancelToken::new());
//! while let Some(event) = events.next().await {
//!     let event = event?;
//!     // Forward the canonical event to the caller.
//! }
//! # Ok(())
//! # }
//! ```

use std::{fmt, sync::Arc};

use azure_core::{credentials::TokenCredential, time::OffsetDateTime};
use azure_identity::DeveloperToolsCredential;
use futures::{StreamExt, TryStreamExt, stream};
use thiserror::Error;
use url::{Host, Url};
use verona_provider::{
    adapter::{
        AdapterInfo, CancelToken, Capabilities, Credentials, LoweredRequest, ProviderAdapter,
        ProviderStream, Secret, WireDialect,
    },
    error::{ErrorDetail, LowerError, ProviderError},
    http::{HttpClient, HttpConfig},
    request::{CanonicalRequest, ModelId},
};
use verona_provider_openai::{
    client::{ClientError, ResponsesTransport},
    lower,
};

const SCOPE: &str = "https://ai.azure.com/.default";

/// Failure to configure an Azure deployment, before any model request.
#[derive(Debug, Error)]
pub enum Error {
    /// Expected a resource origin in the public Azure cloud.
    #[error("expected an Azure OpenAI or Foundry resource origin")]
    Endpoint,
    /// Deployment names are identifiers, independent of model names.
    #[error("use a deployment name with ASCII letters, digits, underscores, periods or hyphens")]
    Deployment,
    /// The Azure SDK could not initialize its developer credential chain.
    #[error("could not initialize the Azure developer credential chain")]
    Identity,
    /// The shared HTTP client or Responses endpoint could not be constructed.
    #[error(transparent)]
    Transport(#[from] ClientError),
}

/// A deployment-scoped Responses client. By default supply an API key in
/// [`Credentials::ApiKey`] at dispatch. For Microsoft Entra ID, configure a
/// [`TokenCredential`] and pass [`Credentials::None`] instead.
#[derive(Clone)]
pub struct Azure {
    transport: ResponsesTransport,
    deployment: ModelId,
    identity: Option<Arc<dyn TokenCredential>>,
    reasoning: bool,
}

impl fmt::Debug for Azure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Azure")
            .field("deployment", &self.deployment)
            .field("entra", &self.identity.is_some())
            .finish_non_exhaustive()
    }
}

impl Azure {
    /// Connect to a named deployment on an Azure OpenAI or Foundry resource.
    ///
    /// # Errors
    /// Rejects invalid resource origins, deployment names and HTTP settings.
    pub fn new(endpoint: &str, deployment: &str) -> Result<Self, Error> {
        let http = HttpClient::new(HttpConfig::default()).map_err(ClientError::Http)?;
        Self::with_http(endpoint, deployment, http)
    }

    /// Share a host-configured HTTP pool. The endpoint is the resource
    /// origin only. The adapter supplies `/openai/v1/responses`.
    ///
    /// # Errors
    /// Rejects credentials, paths, queries, fragments, non-Azure origins
    /// and invalid deployment names. Numeric loopback HTTP is supported
    /// for isolated replay with synthetic credentials.
    pub fn with_http(endpoint: &str, deployment: &str, http: HttpClient) -> Result<Self, Error> {
        if deployment.is_empty()
            || !deployment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return Err(Error::Deployment);
        }
        let mut url = Url::parse(endpoint).map_err(|_| Error::Endpoint)?;
        let namespace = resource(&url)?;
        url.set_path("/openai/v1");
        // Native Responses blocks are bound to a provider. Distinct Azure
        // resources or deployments cannot reuse each other's opaque state.
        let adapter = AdapterInfo::new(
            format!("azure.{namespace}.{deployment}"),
            format!("1-responses-{}", lower::adapter_info().version),
        );
        Ok(Self {
            transport: ResponsesTransport::new(http, url.as_str(), adapter)?,
            deployment: deployment.into(),
            identity: None,
            reasoning: false,
        })
    }

    /// Use the Azure SDK's developer chain (Azure CLI and Azure Developer CLI).
    /// No token is sought until dispatch.
    ///
    /// # Errors
    /// Returns [`Error::Identity`] if the SDK cannot create the chain.
    pub fn with_developer_identity(self) -> Result<Self, Error> {
        let credential = DeveloperToolsCredential::new(None).map_err(|_| Error::Identity)?;
        Ok(self.with_credential(credential))
    }

    /// Use an existing SDK credential, for example a managed identity.
    #[must_use]
    pub fn with_credential(mut self, credential: Arc<dyn TokenCredential>) -> Self {
        self.identity = Some(credential);
        self
    }

    /// Enable reasoning controls and encrypted reasoning replay when the
    /// deployed model supports them. Its deployment name cannot tell us this.
    #[must_use]
    pub fn with_reasoning(mut self, enabled: bool) -> Self {
        self.reasoning = enabled;
        self
    }

    async fn open(
        self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancelToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        if request.adapter != *self.transport.info()
            || request.model != self.deployment
            || !request.headers.is_empty()
            || !serde_json::from_slice::<Target>(&request.body).is_ok_and(|body| {
                body.model == self.deployment.as_str() && body.stream && !body.store
            })
        {
            return Err(ProviderError::InvalidRequest(ErrorDetail::new(
                "unexpected Azure Responses request or deployment",
            )));
        }
        let auth = match (&self.identity, credentials) {
            (None, key @ Credentials::ApiKey(_)) => key,
            (Some(credential), Credentials::None) => {
                let token = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(ProviderError::Cancelled),
                    result = credential.get_token(&[SCOPE], None) => result,
                };
                // SDK errors can contain process output or account details.
                let token = token
                    .ok()
                    .filter(|token| token.expires_on > OffsetDateTime::now_utc())
                    .ok_or_else(|| {
                        ProviderError::Auth(ErrorDetail::new("Azure token acquisition failed"))
                    })?;
                Credentials::BearerToken(Secret::new(token.token.secret()))
            }
            _ => {
                return Err(ProviderError::Auth(ErrorDetail::new(
                    "supply an Azure API key or configure a single Azure SDK credential",
                )));
            }
        };
        Ok(self.transport.stream(&request, auth, cancel))
    }
}

// Verify the prepared target without rewriting the frozen payload.
#[derive(serde::Deserialize)]
struct Target<'a> {
    model: &'a str,
    stream: bool,
    store: bool,
}

fn resource(url: &Url) -> Result<String, Error> {
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(Error::Endpoint);
    }
    match (url.scheme(), url.host()) {
        ("https", Some(Host::Domain(host))) if url.port().is_none() => {
            let (label, suffix) = host.split_once('.').ok_or(Error::Endpoint)?;
            if !matches!(suffix, "openai.azure.com" | "services.ai.azure.com")
                || label.is_empty()
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(Error::Endpoint);
            }
            Ok(format!("resource.{host}"))
        }
        ("http", Some(Host::Ipv4(ip))) if ip.is_loopback() => {
            Ok(format!("loopback-{ip}-{}", url.port().unwrap_or(80)))
        }
        ("http", Some(Host::Ipv6(ip))) if ip.is_loopback() => {
            Ok(format!("loopback-ipv6-{}", url.port().unwrap_or(80)))
        }
        _ => Err(Error::Endpoint),
    }
}

impl ProviderAdapter for Azure {
    fn info(&self) -> AdapterInfo {
        self.transport.info().clone()
    }

    fn deployment_scope(&self) -> Option<Vec<&[u8]>> {
        // An SDK chain can select a different identity after a restart.
        self.identity
            .is_none()
            .then(|| self.transport.deployment_scope())
    }

    fn capabilities(&self, model: &ModelId) -> Capabilities {
        if model != &self.deployment {
            return Capabilities::default();
        }
        Capabilities {
            reasoning: self.reasoning,
            images: true,
            documents: true,
            parallel_tool_calls: true,
            ..Capabilities::default()
        }
    }

    fn dialect(&self, _model: &ModelId) -> WireDialect {
        WireDialect::Responses
    }

    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        if request.model != self.deployment {
            return Err(LowerError::Unsupported {
                what: "use the configured Azure deployment name as the model".into(),
            });
        }
        Ok(lower::lower_for(request, self.info(), self.reasoning)?)
    }

    fn stream(
        &self,
        request: LoweredRequest,
        credentials: Credentials,
        cancel: CancelToken,
    ) -> ProviderStream {
        stream::once(self.clone().open(request, credentials, cancel))
            .try_flatten()
            .boxed()
    }
}

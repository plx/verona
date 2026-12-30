//! Azure OpenAI v1 Responses over HTTPS (#224, #789).
//!
//! One adapter targets one deployment on one resource, named by a
//! [`ResourceOrigin`] and a [`DeploymentName`]. Use the deployment name as
//! the canonical model ID, even when the underlying model has a different
//! name. The shared OpenAI adapter prepares the body, maps errors and
//! decodes SSE.
//!
//! ```no_run
//! use futures::StreamExt;
//! use tokio_util::sync::CancellationToken;
//! use verona_content::item::{Item, Role};
//! use verona_provider::{
//!     adapter::{Credentials, ProviderAdapter},
//!     request::{CanonicalRequest, RequestItem},
//! };
//! use verona_provider_cloud::azure::{Azure, DeploymentName, ResourceOrigin};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let origin = ResourceOrigin::new("https://example.openai.azure.com")?;
//! let client = Azure::new(origin, DeploymentName::new("team-chat")?)?
//!     .with_developer_identity()?;
//! let mut request = CanonicalRequest::new("team-chat");
//! request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hello")));
//! let prepared = client.lower(&request)?;
//! let mut events = client.stream(prepared, Credentials::None, CancellationToken::new());
//! while let Some(event) = events.next().await {
//!     let event = event?;
//!     // Forward the canonical event to the caller.
//! }
//! # Ok(())
//! # }
//! ```

use std::{fmt, str::FromStr, sync::Arc};

use azure_core::{credentials::TokenCredential, time::OffsetDateTime};
use azure_identity::DeveloperToolsCredential;
use futures::{StreamExt, TryStreamExt, stream};
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use url::Host;
use verona_provider::{
    adapter::{
        AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
        WireDialect,
    },
    error::{ErrorDetail, LowerError, ProviderError},
    http::{HttpClient, HttpConfig},
    request::CanonicalRequest,
};
use verona_provider_openai::{
    client::{ClientError, ResponsesTransport},
    lower,
};
use verona_types::secret::Secret;
use verona_types::{
    HttpEndpoint, InvalidEndpoint, ModelId,
    endpoint::{ApiRoot, IntoEndpoint, TlsOrLoopback},
};

const SCOPE: &str = "https://ai.azure.com/.default";

/// Failure to configure an Azure deployment, before any model request.
#[derive(Debug, Error)]
pub enum AzureError {
    /// The configured URL violates the shared endpoint policy.
    #[error("invalid Azure resource URL")]
    Endpoint(#[from] InvalidEndpoint),
    /// Expected a resource origin in the public Azure cloud.
    #[error("expected an Azure OpenAI or Foundry resource origin")]
    Resource,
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

/// The origin of an Azure OpenAI or Foundry resource, such as
/// `https://example.openai.azure.com` or
/// `https://example.services.ai.azure.com`.
///
/// An origin is HTTPS on the default port, with one resource label of ASCII
/// letters, digits and hyphens before `openai.azure.com` or
/// `services.ai.azure.com`, and no credentials, path, query or fragment. A
/// trailing `/` is accepted. Numeric loopback HTTP on any port is also
/// accepted for isolated replay with synthetic credentials.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ResourceOrigin {
    url: HttpEndpoint<TlsOrLoopback>,
    namespace: String,
}

impl ResourceOrigin {
    /// Check a resource origin.
    ///
    /// # Errors
    /// Returns [`AzureError::Endpoint`] for a bad URL or [`AzureError::Resource`]
    /// for a URL outside Azure's resource grammar. The error does not
    /// repeat the input, which could hold credentials.
    pub fn new(origin: impl IntoEndpoint<TlsOrLoopback>) -> Result<Self, AzureError> {
        let url = origin.into_endpoint()?;
        let namespace = resource(&url)?;
        Ok(Self { url, namespace })
    }

    /// The origin as a URL with the root path.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }
}

impl fmt::Display for ResourceOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.url.as_str())
    }
}

impl FromStr for ResourceOrigin {
    type Err = AzureError;

    fn from_str(origin: &str) -> Result<Self, Self::Err> {
        Self::new(origin)
    }
}

/// The name of a model deployment on an Azure resource, such as
/// `team-chat`. A deployment name is independent of the model it serves.
///
/// A name is non-empty and has only ASCII letters, digits, underscores,
/// periods and hyphens.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeploymentName(String);

impl DeploymentName {
    /// Check a deployment name.
    ///
    /// # Errors
    /// Returns [`AzureError::Deployment`] for anything else. The error does not
    /// repeat the input.
    pub fn new(name: impl Into<String>) -> Result<Self, AzureError> {
        let name = name.into();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return Err(AzureError::Deployment);
        }
        Ok(Self(name))
    }

    /// The deployment name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeploymentName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for DeploymentName {
    type Err = AzureError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::new(name)
    }
}

/// Azure takes the deployment name in the request's `model` field.
impl From<DeploymentName> for ModelId {
    fn from(name: DeploymentName) -> Self {
        Self::new(name.0)
    }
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
    /// Returns [`AzureError::Transport`] if the HTTP client cannot be built.
    pub fn new(origin: ResourceOrigin, deployment: DeploymentName) -> Result<Self, AzureError> {
        let http = HttpClient::new(HttpConfig::default()).map_err(ClientError::Http)?;
        Self::with_http(origin, deployment, http)
    }

    /// Share a host-configured HTTP pool. The adapter appends
    /// `/openai/v1/responses` to the resource origin.
    ///
    /// # Errors
    /// Returns [`AzureError::Transport`] if the Responses transport cannot be built.
    pub fn with_http(
        origin: ResourceOrigin,
        deployment: DeploymentName,
        http: HttpClient,
    ) -> Result<Self, AzureError> {
        let ResourceOrigin { url, namespace } = origin;
        let base = HttpEndpoint::<ApiRoot>::from(url).append(["openai", "v1"])?;
        // Native Responses blocks are bound to a provider. Distinct Azure
        // resources or deployments cannot reuse each other's opaque state.
        let adapter = AdapterInfo::new(
            format!("azure.{namespace}.{deployment}"),
            format!("1-responses-{}", lower::adapter_info().version),
        );
        Ok(Self {
            transport: ResponsesTransport::new(http, base, adapter)?,
            deployment: deployment.into(),
            identity: None,
            reasoning: false,
        })
    }

    /// Use the Azure SDK's developer chain (Azure CLI and Azure Developer CLI).
    /// No token is sought until dispatch.
    ///
    /// # Errors
    /// Returns [`AzureError::Identity`] if the SDK cannot create the chain.
    pub fn with_developer_identity(self) -> Result<Self, AzureError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "the SDK's error text never leaves this crate, because it can quote the host's environment"
        )]
        let credential = DeveloperToolsCredential::new(None).map_err(|_| AzureError::Identity)?;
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
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        if request.adapter != *self.transport.info()
            || request.model != self.deployment
            || !request.headers.is_empty()
            || !serde_json::from_slice::<Target<'_>>(&request.body).is_ok_and(|body| {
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

fn resource(endpoint: &HttpEndpoint<TlsOrLoopback>) -> Result<String, AzureError> {
    let url = endpoint.as_url();
    if url.path() != "/" {
        return Err(AzureError::Resource);
    }
    match (url.scheme(), url.host()) {
        ("https", Some(Host::Domain(host))) if url.port().is_none() => {
            let (label, suffix) = host.split_once('.').ok_or(AzureError::Resource)?;
            if !matches!(suffix, "openai.azure.com" | "services.ai.azure.com")
                || label.is_empty()
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(AzureError::Resource);
            }
            Ok(format!("resource.{host}"))
        }
        // TlsOrLoopback has checked HTTP. The namespace additionally needs an IP literal.
        ("http", Some(Host::Ipv4(ip))) => Ok(format!("loopback-{ip}-{}", url.port().unwrap_or(80))),
        ("http", Some(Host::Ipv6(_))) => Ok(format!("loopback-ipv6-{}", url.port().unwrap_or(80))),
        _ => Err(AzureError::Resource),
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
        cancel: CancellationToken,
    ) -> ProviderStream {
        stream::once(self.clone().open(request, credentials, cancel))
            .try_flatten()
            .boxed()
    }
}

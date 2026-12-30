//! Host-approved HTTP OAuth and bounded reauthorization for remote MCP servers (#233).

#[cfg(test)]
mod tests;
mod transport;
pub(crate) use transport::Client;

use std::{fmt, sync::Arc};

use rmcp::transport::{
    auth::{AuthError, AuthorizationManager, AuthorizationMetadataSource, WWWAuthenticateParams},
    streamable_http_client::StreamableHttpError,
};
use tokio::sync::{Mutex, oneshot};
use url::Url;
use verona_credentials::oauth::{
    OAuthError,
    mcp::{ClientMetadata, McpError, ServerMetadata, Target, TokenStore},
};
use verona_log::Span;
use verona_tools::result::ToolError;
use verona_types::{
    error::ErrorChain,
    secret::{ExposeSecret, Secret},
};

type Presentation = dyn Fn(&Url) -> Result<(), OAuthError> + Send + Sync;

/// Discovers an approved server's authorization metadata using RFC 9728 and RFC 8414
/// or `OpenID` Connect. Pass the Bearer challenge from the resource when one is available.
/// The host supplies its approved issuer and canonical audience; a changed issuer
/// must be approved before using it. The returned scopes follow the resource's challenge
/// and published metadata.
///
/// The log gets nothing from the OAuth client of `rmcp`, because that client logs
/// the URL, which can hold a token.
///
/// # Errors
/// Refuses an issuer change, undiscovered metadata, and servers without S256 PKCE.
pub async fn discover(
    url: &Url,
    target: &Target,
    challenge: Option<&str>,
) -> Result<(ServerMetadata, Vec<String>), ToolError> {
    validate_resource(url, target)?;
    // The SDK logs the addresses it asks and rejects, with the path of `url`
    // and sometimes its query (#1312).
    Span::silent()
        .instrument(resolve(url, target, challenge))
        .await
}

async fn resolve(
    url: &Url,
    target: &Target,
    challenge: Option<&str>,
) -> Result<(ServerMetadata, Vec<String>), ToolError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "the SDK's error can quote the URL, which can hold a token"
    )]
    let mut manager = AuthorizationManager::new(url.clone())
        .await
        .map_err(|_| ToolError::failed("invalid MCP OAuth discovery endpoint"))?;
    #[expect(
        clippy::map_err_ignore,
        reason = "the SDK's error can quote the URL, which can hold a token, and the server's answer"
    )]
    let resolution = manager
        .resolve_metadata_from_challenge(challenge)
        .await
        .map_err(|_| ToolError::failed("MCP authorization metadata discovery failed"))?;
    let metadata = resolution.metadata;
    if resolution.source != AuthorizationMetadataSource::ProtectedResourceMetadata
        || metadata.issuer.as_deref() != Some(target.issuer())
        || !metadata
            .code_challenge_methods_supported
            .as_ref()
            .is_some_and(|methods| methods.iter().any(|m| m == "S256"))
    {
        return Err(ToolError::failed(
            "MCP discovery did not verify the approved OAuth issuer and S256 support",
        ));
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "serde's error can quote the server's metadata, and the model can read this text"
    )]
    let server = serde_json::to_value(&metadata)
        .and_then(serde_json::from_value)
        .map_err(|_| ToolError::failed("invalid MCP authorization server metadata"))?;
    manager.set_metadata(metadata);
    Ok((server, manager.select_initial_scopes(&[]).await))
}

/// An HTTP endpoint and the authorization grant approved for it by the host.
/// Clone the endpoint to share an in-flight login across transport connections.
#[derive(Clone)]
pub struct AuthorizedEndpoint(Arc<Settings>);

struct Settings {
    url: Url,
    target: Target,
    server: ServerMetadata,
    client: ClientMetadata,
    store: TokenStore,
    scopes: Vec<String>,
    present: Arc<Presentation>,
    generation: Arc<Mutex<u64>>,
}

impl fmt::Debug for AuthorizedEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorizedEndpoint")
            .field("origin", &self.0.url.origin().ascii_serialization())
            .finish_non_exhaustive()
    }
}

impl AuthorizedEndpoint {
    /// Configures a remote server using its approved canonical resource and validated issuer
    /// metadata. The browser URL presenter runs on a blocking worker. Noninteractive hosts
    /// may return `OAuthError::Presentation` to decline a login.
    ///
    /// # Errors
    /// Rejects endpoints outside the approved audience and metadata naming a different issuer.
    pub fn new(
        url: Url,
        target: Target,
        server: ServerMetadata,
        client: ClientMetadata,
        store: TokenStore,
        scopes: Vec<String>,
        present: impl Fn(&Url) -> Result<(), OAuthError> + Send + Sync + 'static,
    ) -> Result<Self, ToolError> {
        validate_resource(&url, &target)?;
        if server.issuer != target.issuer() {
            return Err(invalid_target());
        }
        Ok(Self(Arc::new(Settings {
            url,
            target,
            server,
            client,
            store,
            scopes,
            present: Arc::new(present),
            generation: Arc::new(Mutex::new(0)),
        })))
    }

    /// Returns the approved URL that can receive this bearer token.
    #[must_use]
    pub fn url(&self) -> &Url {
        &self.0.url
    }

    async fn stored(&self) -> Result<Option<Secret>, Failure> {
        let settings = Arc::clone(&self.0);
        match tokio::task::spawn_blocking(move || settings.store.access_token(&settings.target))
            .await
        {
            Ok(Ok(token)) => Ok(token),
            Ok(Err(McpError::OAuth(OAuthError::Expired | OAuthError::Refresh))) => Ok(None),
            Ok(Err(error)) => Err(refused("could not load the stored grant: ", &error)),
            // The worker panicked or the runtime stops. A panic can hold any text.
            Err(_) => Err(failure("could not load the MCP OAuth grant")),
        }
    }

    async fn replace(
        &self,
        generation: u64,
        rejected: Option<&Secret>,
        extra_scopes: Vec<String>,
    ) -> Result<Secret, Failure> {
        let mut current = Arc::clone(&self.0.generation).lock_owned().await;
        let replacement = self.stored().await?.filter(|token| {
            *current != generation
                || Some(token.expose_secret()) != rejected.map(ExposeSecret::expose_secret)
        });
        let settings = Arc::clone(&self.0);
        let (active, lifetime) = oneshot::channel::<()>();
        #[expect(
            clippy::map_err_ignore,
            reason = "the worker's error says that it panicked or that the runtime stops, and a panic can hold any text"
        )]
        let token = tokio::task::spawn_blocking(move || {
            let mut scopes = settings.store.granted_scopes(&settings.target)?;
            let required = settings.scopes.iter().chain(&extra_scopes);
            if let Some(token) = replacement
                && required.clone().all(|scope| scopes.contains(scope))
            {
                return Ok(Some(token));
            }
            for scope in required {
                if !scopes.contains(scope) {
                    scopes.push(scope.clone());
                }
            }
            settings.store.sign_in_while(
                &settings.target,
                &settings.server,
                &settings.client,
                &scopes,
                || !active.is_closed(),
                |url| (settings.present)(url),
            )?;
            let token = settings.store.access_token(&settings.target)?;
            *current = current.wrapping_add(1);
            Ok::<_, McpError>(token)
        })
        .await
        .map_err(|_| failure("MCP authorization worker stopped"))?
        .map_err(|error| refused("", &error))?
        .ok_or_else(|| failure("MCP authorization did not provide an access token"))?;
        drop(lifetime);
        Ok(token)
    }

    async fn send<T, F, Fut>(&self, uri: &str, send: F) -> Result<T, Failure>
    where
        F: Fn(Option<String>) -> Fut + Send,
        Fut: Future<Output = Result<T, Failure>> + Send,
    {
        if uri != self.url().as_str() {
            return Err(failure("MCP OAuth endpoint changed"));
        }
        let generation = *self.0.generation.lock().await;
        let initial = self.stored().await?;
        let result = send(initial.as_ref().map(|key| key.expose_secret().to_owned())).await;
        if let Err(error) = &result
            && let Some(scopes) = challenge_scopes(error, self.url())
        {
            // Only an HTTP authentication rejection is replayable. Ambiguous connection
            // failures and JSON-RPC errors may follow an already executed tool call.
            let replacement = self.replace(generation, initial.as_ref(), scopes).await?;
            return send(Some(replacement.expose_secret().to_owned())).await;
        }
        result
    }
}

fn validate_resource(url: &Url, target: &Target) -> Result<(), ToolError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "Target::new accepts only a URL, so this cannot fail"
    )]
    let resource = Url::parse(target.resource()).map_err(|_| invalid_target())?;
    let prefix = resource.path().strip_suffix('/').unwrap_or(resource.path());
    if url.origin() != resource.origin()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !url
            .path()
            .strip_prefix(prefix)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
        || resource
            .query()
            .is_some_and(|query| Some(query) != url.query())
    {
        return Err(invalid_target());
    }
    Ok(())
}

fn invalid_target() -> ToolError {
    ToolError::invalid_arguments(
        "MCP endpoint and authorization metadata must match the approved resource and issuer",
    )
}

type Failure = StreamableHttpError<reqwest::Error>;

fn failure(message: &'static str) -> Failure {
    StreamableHttpError::UnexpectedServerResponse(message.into())
}

/// Why Verona has no token for a request. No [`McpError`] holds a token, a URL
/// or an answer of the issuer, so the text can keep its causes (#791).
///
/// The text cannot be an `UnexpectedServerResponse`. The transport takes an
/// owned text there for the body of a response, and leaves it out.
fn refused(step: &str, error: &McpError) -> Failure {
    StreamableHttpError::Auth(AuthError::AuthorizationFailed(format!(
        "{step}{}",
        ErrorChain::new(error)
    )))
}

fn challenge_scopes(error: &Failure, url: &Url) -> Option<Vec<String>> {
    let header = match error {
        StreamableHttpError::AuthRequired(challenge) => &challenge.www_authenticate_header,
        StreamableHttpError::InsufficientScope(challenge) if challenge.can_upgrade() => {
            &challenge.www_authenticate_header
        }
        StreamableHttpError::HttpStatus(status) if status.status == 401 => return Some(Vec::new()),
        StreamableHttpError::Client(error)
            if error.status() == Some(reqwest::StatusCode::UNAUTHORIZED) =>
        {
            return Some(Vec::new());
        }
        _ => return None,
    };
    let scheme = header.split_ascii_whitespace().next()?;
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return None;
    }
    // The SDK logs `url` when it rejects the metadata address in the header.
    let scopes = Span::silent()
        .in_scope(|| WWWAuthenticateParams::parse(header, url))
        .scope
        .unwrap_or_default();
    Some(scopes.split_whitespace().map(str::to_owned).collect())
}

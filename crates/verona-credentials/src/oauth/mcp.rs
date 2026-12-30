//! Native OAuth credentials for MCP HTTP servers (#200).
//!
//! The host supplies the issuer and canonical resource from validated discovery
//! metadata. Server aliases serving the same protected resource share a grant.
//! Access tokens are audience-bound, so neither a different resource at the
//! same issuer nor an identical resource at a new issuer can reuse that grant.
//!
//! A host publishes its public client document at its own HTTPS address:
//!
//! ```
//! use verona_credentials::oauth::mcp::ClientMetadata;
//!
//! let address = "https://client.example/oauth/verona.json";
//! let client = ClientMetadata::new(address, "Verona")?;
//! let document = client.document();
//! assert_eq!(document["client_id"], address);
//! # Ok::<(), verona_credentials::oauth::mcp::McpError>(())
//! ```

mod registration;
#[cfg(test)]
mod tests;

pub use registration::ClientMetadata;

use std::sync::Arc;

use serde::Deserialize;
use url::Url;
use verona_types::secret::Secret;
use verona_types::{
    HttpEndpoint,
    endpoint::OAuthUrl,
    time::{Clock, SystemClock},
};

use super::{OAuthAccount, OAuthClient, OAuthError, http};
use crate::keychain::{CredentialName, CredentialStore, StoreError};

// Issuers and resource indicators are grant identifiers. Unlike the
// request endpoints, their HTTP spelling must stay an IP literal.
fn identifier(raw: &str) -> Result<Url, McpError> {
    let url = HttpEndpoint::<OAuthUrl>::new(raw)
        .map_err(OAuthError::from)?
        .into_url();
    if url.scheme() == "http" && url.domain().is_some() {
        return Err(McpError::Identifier);
    }
    Ok(url)
}

/// The authorization server and audience of one MCP grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    issuer: String,
    resource: String,
}

impl Target {
    /// Keeps the issuer's exact identifier and canonicalizes the resource URL.
    ///
    /// # Errors
    /// Rejects insecure or malformed endpoints, fragments, userinfo and issuer queries.
    pub fn new(issuer: &str, resource: &str) -> Result<Self, McpError> {
        if identifier(issuer)?.query().is_some() {
            return Err(McpError::Issuer);
        }
        Ok(Self {
            issuer: issuer.to_owned(),
            resource: identifier(resource)?.into(),
        })
    }

    /// Returns the exact issuer identifier used for OAuth issuer comparison.
    #[must_use]
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    /// Returns the resource indicator sent to the issuer.
    #[must_use]
    pub fn resource(&self) -> &str {
        &self.resource
    }
}

/// The client-registration and authorization fields from discovered server metadata.
/// Discovery and verification of the document against the selected issuer belong to the host.
#[derive(Clone, Deserialize)]
pub struct ServerMetadata {
    /// RFC 8414 issuer identifier, compared as an exact string.
    pub issuer: String,
    /// PKCE authorization endpoint advertised by this issuer.
    pub authorization_endpoint: HttpEndpoint<OAuthUrl>,
    /// Code exchange and refresh endpoint advertised by this issuer.
    pub token_endpoint: HttpEndpoint<OAuthUrl>,
    /// Whether the server accepts HTTPS Client ID Metadata Document URLs.
    #[serde(default)]
    pub client_id_metadata_document_supported: bool,
    /// Whether the authorization response must carry the issuer per RFC 9207.
    #[serde(default)]
    pub authorization_response_iss_parameter_supported: bool,
    /// Optional RFC 7591 endpoint. Check only when dynamic registration
    /// is needed, so a disabled fallback cannot block a registered client.
    pub registration_endpoint: Option<String>,
}

impl std::fmt::Debug for ServerMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The issuer and optional registration URL are still raw strings.
        f.debug_struct("ServerMetadata")
            .field("authorization_endpoint", &self.authorization_endpoint)
            .field("token_endpoint", &self.token_endpoint)
            .finish_non_exhaustive()
    }
}

/// Issuer, registration, storage or OAuth errors. Messages exclude token and response bodies.
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    /// OAuth sign-in, refresh or input validation failed.
    #[error(transparent)]
    OAuth(#[from] OAuthError),
    /// Storage for the registration or grant was unavailable.
    #[error(transparent)]
    Storage(#[from] StoreError),
    /// The discovered authorization server does not match the selected issuer.
    #[error("MCP authorization server issuer is invalid or does not match the selected issuer")]
    Issuer,
    /// Plain HTTP grant identifiers require an explicit loopback address.
    #[error("MCP grant identifiers require HTTPS or a loopback IP literal")]
    Identifier,
    /// The client metadata document URL or name was unsuitable.
    #[error("MCP client metadata needs a name and an HTTPS document URL with a path")]
    Metadata,
    /// The issuer advertises neither supported registration mechanism.
    #[error("MCP authorization server requires a pre-registered client")]
    Unregistered,
    /// The issuer did not register a usable native public client.
    #[error("MCP public client registration failed")]
    Registration,
}

/// Native keychain namespaces for MCP grants and legacy client registrations.
#[derive(Debug, Clone)]
pub struct TokenStore {
    grants: CredentialStore,
    registrations: CredentialStore,
    clock: Arc<dyn Clock>,
}

impl TokenStore {
    /// Selects native keychain namespaces under the supplied Verona home without accessing them.
    #[must_use]
    pub fn new(store: &CredentialStore) -> Self {
        Self {
            grants: store.native_vault("mcp-grants"),
            registrations: store.native_vault("mcp-clients"),
            clock: Arc::new(SystemClock),
        }
    }

    /// Decides whether a grant is fresh, and stamps new grants, by the time
    /// `clock` reads instead of the system's ([`OAuthAccount::with_clock`]).
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    fn account(&self, target: &Target) -> OAuthAccount {
        OAuthAccount {
            store: self.grants.clone(),
            name: key("verona.mcp.grant.v1", &target.issuer, &target.resource),
            clock: Arc::clone(&self.clock),
        }
    }

    /// Reads an access token for this exact issuer and resource, refreshing it when due.
    ///
    /// # Errors
    /// Reports a failed refresh or access to native storage.
    pub fn access_token(&self, target: &Target) -> Result<Option<Secret>, McpError> {
        Ok(self.account(target).access_token()?)
    }

    /// Reads the scopes granted by the issuer so a scope upgrade can retain earlier access.
    /// Older records and absent grants return an empty list.
    ///
    /// # Errors
    /// Reports an invalid credential record or native storage failure.
    pub fn granted_scopes(&self, target: &Target) -> Result<Vec<String>, McpError> {
        Ok(self
            .account(target)
            .read()?
            .map_or_else(Vec::new, |record| record.scopes.clone()))
    }

    /// Removes the selected grant. Registrations shared by other resources remain usable.
    ///
    /// # Errors
    /// Reports native storage failures.
    pub fn remove(&self, target: &Target) -> Result<bool, McpError> {
        Ok(self.account(target).remove()?)
    }

    /// Obtains the client identifier and signs in to this resource with browser PKCE
    /// while a host request remains active. A present callback issuer is checked before
    /// exchanging the authorization code. The host presents the browser URL on a
    /// blocking worker as for ordinary OAuth. Cancelling the request stops the loopback
    /// listener and prevents a later callback from replacing the stored grant.
    ///
    /// # Errors
    /// Reports cancellation, issuer mismatches, registration, authorization or native
    /// storage failures.
    pub fn sign_in_while(
        &self,
        target: &Target,
        server: &ServerMetadata,
        metadata: &ClientMetadata,
        scopes: &[String],
        active: impl Fn() -> bool,
        present: impl FnOnce(&Url) -> Result<(), OAuthError>,
    ) -> Result<(), McpError> {
        if !active() {
            return Err(OAuthError::Cancelled.into());
        }
        if server.issuer != target.issuer {
            return Err(McpError::Issuer);
        }
        let id = metadata.client_id(&self.registrations, server)?;
        let mut client = OAuthClient::new(id, server.token_endpoint.clone())?;
        client.resource = Some(target.resource.clone());
        client.response_issuer = Some((
            target.issuer.clone(),
            server.authorization_response_iss_parameter_supported,
        ));
        client.scopes = scopes.to_vec();
        Ok(client.sign_in_browser_while(
            &self.account(target),
            server.authorization_endpoint.clone(),
            active,
            present,
        )?)
    }
}

/// The credential name for an issuer and a subject: a BLAKE3 hash keyed by
/// `domain`, written as 64 hex digits.
fn key(domain: &'static str, issuer: &str, subject: &str) -> CredentialName {
    let mut digest = blake3::Hasher::new_derive_key(domain);
    // Frame the tuple so adjacent issuer and resource bytes cannot overlap.
    digest.update(&(issuer.len() as u64).to_be_bytes());
    digest.update(issuer.as_bytes());
    digest.update(subject.as_bytes());
    CredentialName::from_hash(&digest.finalize())
}

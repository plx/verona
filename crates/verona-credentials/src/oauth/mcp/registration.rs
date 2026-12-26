//! Client ID Metadata Documents and issuer-bound legacy registrations (#200).

use std::collections::BTreeMap;

use oauth2::SyncHttpClient;
use serde::Deserialize;
use serde_json::{Value, json};
use verona_types::secret::{ExposeSecret, Secret};

use super::{HttpEndpoint, McpError, OAuthError, OAuthUrl, ServerMetadata, http, identifier, key};
use crate::{keychain::CredentialStore, oauth::browser::CALLBACK};

/// Identity of the host's native MCP client. The host publishes [the document](Self::document)
/// at its HTTPS client ID URL, which is portable across issuers.
#[derive(Debug, Clone)]
pub struct ClientMetadata {
    url: String,
    name: String,
    registered: BTreeMap<String, String>,
}

impl ClientMetadata {
    /// Constructs a native client whose OAuth redirect uses Verona's loopback callback.
    ///
    /// # Errors
    /// Rejects missing names and URLs without an HTTPS origin and non-root path.
    pub fn new(document_url: &str, name: &str) -> Result<Self, McpError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "Metadata says the whole rule for the URL, which the host wrote"
        )]
        let url = identifier(document_url).map_err(|_| McpError::Metadata)?;
        if name.trim().is_empty() || url.scheme() != "https" || url.path() == "/" {
            return Err(McpError::Metadata);
        }
        Ok(Self {
            url: document_url.to_owned(),
            name: name.to_owned(),
            registered: BTreeMap::new(),
        })
    }

    /// Adds a public client ID previously registered with this exact issuer.
    ///
    /// # Errors
    /// Rejects an invalid issuer or an empty client identifier.
    pub fn with_registration(mut self, issuer: &str, id: &str) -> Result<Self, McpError> {
        if identifier(issuer)?.query().is_some() || id.trim().is_empty() {
            return Err(McpError::Registration);
        }
        self.registered.insert(issuer.to_owned(), id.to_owned());
        Ok(self)
    }

    /// Returns the public JSON document to serve at this client's metadata URL.
    #[must_use]
    pub fn document(&self) -> Value {
        let mut doc = self.native_metadata();
        doc["client_id"] = Value::String(self.url.clone());
        doc
    }

    fn native_metadata(&self) -> Value {
        json!({
            "client_name": self.name,
            "redirect_uris": [format!("http://127.0.0.1{CALLBACK}")],
            "response_types": ["code"],
            "grant_types": ["authorization_code", "refresh_token"],
            "application_type": "native",
            "token_endpoint_auth_method": "none"
        })
    }

    pub(super) fn client_id(
        &self,
        registrations: &CredentialStore,
        server: &ServerMetadata,
    ) -> Result<String, McpError> {
        if let Some(id) = self.registered.get(&server.issuer) {
            return Ok(id.clone());
        }
        if server.client_id_metadata_document_supported {
            return Ok(self.url.clone());
        }
        let name = key("verona.mcp.client.v1", &server.issuer, &self.url);
        if let Some(id) = registrations.get(&name)? {
            return Ok(id.expose_secret().to_owned());
        }
        let endpoint = server
            .registration_endpoint
            .as_deref()
            .ok_or(McpError::Unregistered)?;
        let endpoint = HttpEndpoint::<OAuthUrl>::new(endpoint).map_err(OAuthError::from)?;
        let _guard = registrations.account_lock(&name)?;
        if let Some(id) = registrations.get(&name)? {
            return Ok(id.expose_secret().to_owned());
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "every part was checked before, and http's error says only that one is invalid"
        )]
        let request = oauth2::http::Request::builder()
            .method("POST")
            .uri(endpoint.as_str())
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .body(self.native_metadata().to_string().into_bytes())
            .map_err(|_| McpError::Registration)?;
        let response = http::Http::new()?.call(request)?;
        if response.status() != oauth2::http::StatusCode::CREATED {
            return Err(McpError::Registration);
        }
        #[expect(
            clippy::map_err_ignore,
            reason = "serde's error can quote the server's answer"
        )]
        let grant: Registered =
            serde_json::from_slice(response.body()).map_err(|_| McpError::Registration)?;
        if grant.client_id.trim().is_empty()
            || grant
                .token_endpoint_auth_method
                .as_deref()
                .is_some_and(|method| method != "none")
        {
            return Err(McpError::Registration);
        }
        registrations.add(&name, &Secret::new(grant.client_id.as_str()))?;
        Ok(grant.client_id)
    }
}

#[derive(Deserialize)]
struct Registered {
    client_id: String,
    token_endpoint_auth_method: Option<String>,
}

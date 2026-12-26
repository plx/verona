//! Native public-client OAuth sign-in and refresh (#199).
//!
//! Browser sign-in uses an ephemeral loopback listener, S256 PKCE and state.
//! Device sign-in delegates polling to the OAuth client, reports each request
//! that gets no usable answer, and keeps the pause that the service asked for
//! until the code expires (`device`, #1496, #1514, #1543). Tokens and the
//! endpoint that issued them share one native keychain record.
//!
//! An account decides whether its token is fresh, and whether a device code
//! has expired, by the time its [`Clock`] reads
//! ([`OAuthAccount::with_clock`], [`SystemClock`] by default). The record
//! stores expiry and refresh times as whole seconds since the Unix epoch.

mod browser;
mod device;
mod http;
pub mod mcp;
#[cfg(test)]
mod tests;

use std::{
    io,
    sync::Arc,
    thread,
    time::{Duration, SystemTime},
};

use oauth2::{
    AuthType, ClientId, DeviceAuthorizationUrl, DeviceCodeErrorResponse,
    DeviceCodeErrorResponseType, ErrorResponse, RefreshToken, RequestTokenError, Scope,
    StandardDeviceAuthorizationResponse, TokenResponse, TokenUrl,
    basic::{BasicClient, BasicTokenResponse, BasicTokenType},
};
use serde::{Deserialize, Serialize};
use url::Url;
use verona_provider::http::proxy::ProxyVariableError;
use verona_types::secret::{ExposeSecret, Secret};
use verona_types::{
    HttpEndpoint, InvalidEndpoint,
    endpoint::{IntoEndpoint, OAuthUrl},
    time::{Clock, SystemClock, Timestamp},
};

use crate::keychain::{CredentialName, CredentialStore, StoreError};

/// OAuth failures are safe for logs. They exclude URLs, callbacks, server responses and secrets.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    /// The configured endpoint is malformed or permits a non-loopback plaintext connection.
    #[error("invalid OAuth endpoint")]
    Endpoint(#[from] InvalidEndpoint),
    /// A required public-client setting is absent.
    #[error("the OAuth client id and requested flow endpoint are required")]
    Configuration,
    /// The local redirect could not be served.
    #[error("could not receive the OAuth callback on loopback")]
    Callback(#[source] io::Error),
    /// Sign-in expired while waiting for the browser callback, or the device code expired while
    /// the token endpoint still answered.
    #[error("OAuth sign-in timed out")]
    Timeout,
    /// The resource owner declined the authorization request.
    #[error("OAuth authorization was declined")]
    Denied,
    /// A callback or authorization instruction could not be presented.
    #[error("could not present OAuth authorization instructions")]
    Presentation,
    /// The HTTP request failed or its response exceeded the body limit.
    #[error("the request to the OAuth endpoint failed")]
    Transport(#[source] TransportFailure),
    /// The client cannot read a proxy variable, so no request was sent.
    #[error(transparent)]
    Proxy(#[from] ProxyVariableError),
    /// The issuer asked for a later retry or temporarily failed to serve a request.
    #[error("the OAuth service is temporarily unavailable")]
    Unavailable,
    /// The token endpoint rejected the exchange or supplied unusable tokens.
    #[error("the OAuth token exchange failed")]
    Exchange,
    /// A refresh failed. The existing record is preserved.
    #[error("OAuth token refresh failed; sign in again if authorization has expired")]
    Refresh,
    /// The calling host abandoned an interactive login.
    #[error("OAuth sign-in cancelled")]
    Cancelled,
    /// A stored, expired credential has no refresh token.
    #[error("the OAuth credential expired; sign in again")]
    Expired,
    /// A stored token record cannot be decoded.
    #[error("the stored OAuth credential is invalid; sign in again")]
    Record,
    /// Native storage or its account-level lock could not be used.
    #[error(transparent)]
    Storage(#[from] StoreError),
}

/// Why an OAuth request got no usable response.
///
/// It stands in for the HTTP client's error, which can hold the URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransportFailure {
    /// The HTTP client or the request could not be built.
    #[error("the request could not be built")]
    Build,
    /// Nothing listens at the address of the endpoint, or of the proxy before it.
    #[error("connection refused")]
    Refused,
    /// The connection could not be made for another reason, such as an unknown host or TLS.
    #[error("could not connect")]
    Connect,
    /// The response did not arrive in time.
    #[error("the server did not answer in time")]
    TimedOut,
    /// The connection failed after it was made.
    #[error("the connection failed")]
    Interrupted,
    /// The response is over the body limit.
    #[error("the response is too large")]
    TooLarge,
    /// The thread that made the request panicked.
    #[error("the request stopped unexpectedly")]
    Panicked,
}

type PublicClient = BasicClient<
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointNotSet,
    oauth2::EndpointSet,
>;

/// Public client registration supplied by the host. No client secret is needed.
#[derive(Debug, Clone)]
pub struct OAuthClient {
    client_id: String,
    token_url: HttpEndpoint<OAuthUrl>,
    scopes: Vec<String>,
    resource: Option<String>,
    response_issuer: Option<(String, bool)>,
}

impl OAuthClient {
    /// Creates a public-client registration that will exchange and refresh tokens at `token_url`.
    ///
    /// # Errors
    /// Rejects an empty client ID or an unsafe endpoint URL.
    pub fn new(
        client_id: impl Into<String>,
        token_url: impl IntoEndpoint<OAuthUrl>,
    ) -> Result<Self, OAuthError> {
        let client_id = client_id.into();
        if client_id.trim().is_empty() {
            return Err(OAuthError::Configuration);
        }
        Ok(Self {
            client_id,
            token_url: token_url.into_endpoint()?,
            scopes: Vec::new(),
            resource: None,
            response_issuer: None,
        })
    }

    /// Adds an authorization scope, preserving the caller's order.
    #[must_use]
    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scopes.push(scope.into());
        self
    }

    /// Binds a loopback callback, presents the authorization URL, and stores the resulting grant.
    /// A CLI may print the URL or open the system browser in `present`.
    /// This is a blocking operation. Async hosts should run it on a blocking worker.
    ///
    /// # Errors
    /// Reports invalid configuration, timeout, denial, transport or storage errors.
    pub fn sign_in_browser(
        &self,
        account: &OAuthAccount,
        authorization_url: impl IntoEndpoint<OAuthUrl>,
        present: impl FnOnce(&Url) -> Result<(), OAuthError>,
    ) -> Result<(), OAuthError> {
        self.sign_in_browser_while(
            account,
            authorization_url.into_endpoint()?,
            || true,
            present,
        )
    }

    fn sign_in_browser_while(
        &self,
        account: &OAuthAccount,
        authorization_url: HttpEndpoint<OAuthUrl>,
        active: impl Fn() -> bool,
        present: impl FnOnce(&Url) -> Result<(), OAuthError>,
    ) -> Result<(), OAuthError> {
        let tokens = browser::authorize(self, authorization_url, &active, present)?;
        if !active() {
            return Err(OAuthError::Cancelled);
        }
        account.replace(self, &tokens)
    }

    /// Requests a device code, presents its verification URI and user code, and polls until done.
    /// This is a blocking operation. Async hosts should run it on a blocking worker.
    ///
    /// A poll that fails can succeed later, so polling goes on until the code expires. `waiting`
    /// gets such a failure at once, so that a host can tell the person who waits. It gets the
    /// next one only if the reason changed or the token endpoint has answered in between.
    ///
    /// The pause between two polls is never shorter than the one that the service asked for, and
    /// is at least 5 seconds if the service asked for none or for zero. It grows after each poll
    /// that timed out. A pause that would go past the end of the code ends with the code, and no
    /// poll follows it.
    ///
    /// # Errors
    /// Reports invalid configuration, a denied or expired grant, transport or storage errors.
    /// A service that asks for a pause of more than 136 years gets [`OAuthError::Exchange`]
    /// before `present` is called.
    /// If the last poll before the code expired failed, the error is that failure and not
    /// [`OAuthError::Timeout`]. [`TransportFailure::Build`] and [`TransportFailure::TooLarge`]
    /// cannot pass by themselves, so they end the sign-in at once.
    pub fn sign_in_device(
        &self,
        account: &OAuthAccount,
        device_url: impl IntoEndpoint<OAuthUrl>,
        present: impl FnOnce(&Url, &str) -> Result<(), OAuthError>,
        waiting: impl FnMut(&OAuthError),
    ) -> Result<(), OAuthError> {
        self.sign_in_device_with(
            account,
            device_url.into_endpoint()?,
            present,
            waiting,
            thread::sleep,
        )
    }

    fn sign_in_device_with(
        &self,
        account: &OAuthAccount,
        device_url: HttpEndpoint<OAuthUrl>,
        present: impl FnOnce(&Url, &str) -> Result<(), OAuthError>,
        waiting: impl FnMut(&OAuthError),
        sleep: impl Fn(Duration),
    ) -> Result<(), OAuthError> {
        let endpoint = DeviceAuthorizationUrl::from_url(device_url.into_url());
        let client = self.base().set_device_authorization_url(endpoint);
        let http = http::Http::new()?;
        let mut request = client.exchange_device_code();
        for scope in &self.scopes {
            request = request.add_scope(Scope::new(scope.clone()));
        }
        let grant: StandardDeviceAuthorizationResponse =
            request.request(&http).map_err(sign_in_error)?;
        let terms = device::Terms::new(&grant)?;
        let verification = HttpEndpoint::<OAuthUrl>::new(grant.verification_uri().as_str())?;
        present(verification.as_url(), grant.user_code().secret())?;
        let tokens = device::poll(
            &self.base(),
            &grant,
            &terms,
            &http,
            &*account.clock,
            waiting,
            sleep,
        )?;
        account.replace(self, &tokens)
    }

    fn base(&self) -> PublicClient {
        BasicClient::new(ClientId::new(self.client_id.clone()))
            .set_auth_type(AuthType::RequestBody)
            .set_token_uri(TokenUrl::from_url(self.token_url.as_url().clone()))
    }
}

/// A named OAuth identity in the native keychain for a particular Verona home.
///
/// Two accounts are equal when they name the same record, whatever clocks
/// they read.
#[derive(Debug, Clone)]
pub struct OAuthAccount {
    store: CredentialStore,
    name: CredentialName,
    clock: Arc<dyn Clock>,
}

impl PartialEq for OAuthAccount {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.store.same_location(&other.store)
    }
}
impl Eq for OAuthAccount {}

impl OAuthAccount {
    /// Selects the separate, native-only OAuth namespace belonging to this store.
    #[must_use]
    pub fn new(store: &CredentialStore, name: CredentialName) -> Self {
        Self {
            store: store.native_vault("oauth"),
            name,
            clock: Arc::new(SystemClock),
        }
    }

    /// Decides freshness, stamps new grants and expires device codes by the
    /// time `clock` reads, instead of the system's.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Lists OAuth account names without reading token values.
    ///
    /// # Errors
    /// Reports a keychain metadata or host storage failure, or a stored name
    /// that is not a valid [`CredentialName`].
    pub fn names(store: &CredentialStore) -> Result<Vec<CredentialName>, OAuthError> {
        Ok(store.native_vault("oauth").list()?)
    }

    /// Deletes a grant while excluding an in-flight refresh for this account.
    ///
    /// # Errors
    /// Reports a host storage or keychain failure.
    pub fn remove(&self) -> Result<bool, OAuthError> {
        if !self.store.list()?.contains(&self.name) {
            return Ok(false);
        }
        let _guard = self.store.account_lock(&self.name)?;
        Ok(self.store.remove(&self.name)?)
    }

    /// Returns the access token, refreshing before expiry. Concurrent refreshes for
    /// the same account coalesce, including across processes.
    ///
    /// # Errors
    /// Reports an expired grant, refresh failure or keychain error.
    pub fn access_token(&self) -> Result<Option<Secret>, OAuthError> {
        let Some(record) = self.read()? else {
            return Ok(None);
        };
        if record.is_fresh(self.clock.now())? {
            return Ok(Some(record.access_token));
        }
        let _guard = self.store.account_lock(&self.name)?;
        let Some(record) = self.read()? else {
            return Ok(None);
        };
        if record.is_fresh(self.clock.now())? {
            return Ok(Some(record.access_token));
        }
        // reqwest's blocking client owns its runtime. Resolution may be called
        // by a synchronous host or from within an existing async runtime.
        let mut client = OAuthClient::new(&record.client_id, &record.token_url)?;
        client.resource.clone_from(&record.resource);
        client.scopes.clone_from(&record.scopes);
        let previous = record.refresh_token.ok_or(OAuthError::Expired)?;
        // The OAuth client takes ownership of a String on this boundary.
        let token = RefreshToken::new(previous.expose_secret().to_owned());
        #[expect(
            clippy::map_err_ignore,
            reason = "the join error is the panic's payload, which the panic hook has reported"
        )]
        let tokens = thread::scope(|scope| {
            scope
                .spawn(|| {
                    let base = client.base();
                    let mut refresh = base.exchange_refresh_token(&token);
                    if let Some(resource) = &client.resource {
                        refresh = refresh.add_extra_param("resource", resource);
                    }
                    refresh.request(&http::Http::new()?).map_err(refresh_error)
                })
                .join()
                .map_err(|_| OAuthError::Transport(TransportFailure::Panicked))?
        })?;
        let replacement =
            Record::from_response(&client, &tokens, Some(previous), self.clock.now())?;
        self.save(&replacement)?;
        Ok(Some(replacement.access_token))
    }

    #[expect(
        clippy::map_err_ignore,
        reason = "serde's error can quote a token from the record"
    )]
    fn read(&self) -> Result<Option<Record>, OAuthError> {
        self.store
            .get(&self.name)?
            .map(|value| {
                serde_json::from_str(value.expose_secret()).map_err(|_| OAuthError::Record)
            })
            .transpose()
    }

    fn replace(&self, client: &OAuthClient, tokens: &BasicTokenResponse) -> Result<(), OAuthError> {
        let record = Record::from_response(client, tokens, None, self.clock.now())?;
        let _guard = self.store.account_lock(&self.name)?;
        self.save(&record)
    }

    fn save(&self, record: &Record) -> Result<(), OAuthError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "a record has only text and numbers, so it always serializes"
        )]
        let value = serde_json::to_string(record).map_err(|_| OAuthError::Record)?;
        self.store.add(&self.name, &Secret::new(value))?;
        Ok(())
    }
}

/// Why a sign-in request failed. An answer that is an error or does not parse
/// is only [`OAuthError::Exchange`], because its text is the server's.
fn sign_in_error<T: ErrorResponse + 'static>(
    error: RequestTokenError<OAuthError, T>,
) -> OAuthError {
    match error {
        RequestTokenError::Request(error) => error,
        RequestTokenError::ServerResponse(_)
        | RequestTokenError::Parse(..)
        | RequestTokenError::Other(_) => OAuthError::Exchange,
    }
}

/// Why no token came for a device code, if the last poll got an answer.
fn device_error(error: RequestTokenError<OAuthError, DeviceCodeErrorResponse>) -> OAuthError {
    if let RequestTokenError::ServerResponse(response) = &error {
        match response.error() {
            DeviceCodeErrorResponseType::AccessDenied => return OAuthError::Denied,
            DeviceCodeErrorResponseType::ExpiredToken => return OAuthError::Timeout,
            DeviceCodeErrorResponseType::AuthorizationPending
            | DeviceCodeErrorResponseType::SlowDown
            | DeviceCodeErrorResponseType::Basic(_) => {}
        }
    }
    sign_in_error(error)
}

fn refresh_error(
    error: RequestTokenError<OAuthError, oauth2::basic::BasicErrorResponse>,
) -> OAuthError {
    use oauth2::basic::BasicErrorResponseType;
    match error {
        RequestTokenError::Request(error) => error,
        RequestTokenError::ServerResponse(response) => match response.error() {
            BasicErrorResponseType::Extension(name)
                if matches!(name.as_str(), "server_error" | "temporarily_unavailable") =>
            {
                OAuthError::Unavailable
            }
            BasicErrorResponseType::InvalidGrant
            | BasicErrorResponseType::InvalidClient
            | BasicErrorResponseType::UnauthorizedClient => OAuthError::Refresh,
            _ => OAuthError::Exchange,
        },
        RequestTokenError::Parse(..) | RequestTokenError::Other(_) => OAuthError::Exchange,
    }
}

/// `at` in the type that `oauth2` converts from. A time before the epoch gives the epoch.
fn system_time(at: Timestamp) -> SystemTime {
    SystemTime::UNIX_EPOCH + at.saturating_duration_since(Timestamp::UNIX_EPOCH)
}

/// The whole seconds since the Unix epoch that a record stores for `at`,
/// rounded down. A time before the epoch stores 0.
fn stored_secs(at: Timestamp) -> u64 {
    u64::try_from(at.as_unix_secs()).unwrap_or(0)
}

/// The time a record's whole seconds name. A value past `i64::MAX` seconds
/// saturates at [`Timestamp::MAX`].
fn stored_time(secs: u64) -> Timestamp {
    Timestamp::from_unix_secs(i64::try_from(secs).unwrap_or(i64::MAX))
}

#[derive(Serialize, Deserialize)]
struct Record {
    client_id: String,
    token_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resource: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scopes: Vec<String>,
    #[serde(with = "access")]
    access_token: Secret,
    #[serde(default, with = "refresh")]
    refresh_token: Option<Secret>,
    /// Whole seconds since the Unix epoch.
    expires_at: Option<u64>,
    /// Whole seconds since the Unix epoch.
    refresh_at: Option<u64>,
}

// Only native vault records may serialize these tokens. Keep this conversion
// local to the two fields so a credential never acquires a Serialize impl.
mod access {
    use super::{Deserialize, ExposeSecret, Secret};

    pub(super) fn serialize<S: serde::Serializer>(
        token: &Secret,
        out: S,
    ) -> Result<S::Ok, S::Error> {
        out.serialize_str(token.expose_secret())
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        input: D,
    ) -> Result<Secret, D::Error> {
        String::deserialize(input).map(Secret::from)
    }
}

mod refresh {
    use super::{Deserialize, ExposeSecret, Secret, Serialize};

    #[expect(
        clippy::ref_option,
        reason = "serde passes a reference to the entire field"
    )]
    pub(super) fn serialize<S: serde::Serializer>(
        token: &Option<Secret>,
        out: S,
    ) -> Result<S::Ok, S::Error> {
        token
            .as_ref()
            .map(ExposeSecret::expose_secret)
            .serialize(out)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        input: D,
    ) -> Result<Option<Secret>, D::Error> {
        Option::<String>::deserialize(input).map(|token| token.map(Secret::from))
    }
}

impl Record {
    /// The record for a token response that arrived at `now`.
    fn from_response(
        client: &OAuthClient,
        response: &BasicTokenResponse,
        previous: Option<Secret>,
        now: Timestamp,
    ) -> Result<Self, OAuthError> {
        let access = response.access_token().secret();
        if response.token_type() != &BasicTokenType::Bearer
            || access.trim().is_empty()
            || response
                .expires_in()
                .is_some_and(|duration| duration.is_zero())
        {
            return Err(OAuthError::Exchange);
        }
        let ttl = response.expires_in().map(|d| d.as_secs());
        Ok(Self {
            client_id: client.client_id.clone(),
            token_url: client.token_url.as_str().to_owned(),
            resource: client.resource.clone(),
            scopes: response.scopes().map_or_else(
                || client.scopes.clone(),
                |scopes| {
                    scopes
                        .iter()
                        .map(|scope| scope.as_str().to_owned())
                        .collect()
                },
            ),
            access_token: Secret::from(access.as_str()),
            refresh_token: response
                .refresh_token()
                .map(|s| Secret::from(s.secret().as_str()))
                .or(previous),
            expires_at: ttl
                .map(|seconds| stored_secs(now.saturating_add(Duration::from_secs(seconds)))),
            refresh_at: ttl.map(|seconds| {
                let after = seconds
                    .saturating_sub((seconds / 10).clamp(1, 60))
                    .max(seconds.min(1));
                stored_secs(now.saturating_add(Duration::from_secs(after)))
            }),
        })
    }

    /// Whether the access token precedes its refresh time or, for a grant
    /// without a refresh token, its expiry.
    fn is_fresh(&self, now: Timestamp) -> Result<bool, OAuthError> {
        let deadline = if self.refresh_token.is_some() {
            self.refresh_at
        } else {
            self.expires_at
        };
        if deadline.is_none_or(|due| now < stored_time(due)) {
            return Ok(true);
        }
        if self.refresh_token.is_none() {
            return Err(OAuthError::Expired);
        }
        Ok(false)
    }
}

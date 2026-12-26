//! The shared HTTP client every provider adapter sends requests through.
//!
//! Owned by #53 (HTTP client and retry mechanics). The constructor options,
//! `BlockingHttpClient` and the bounded body reader are owned by #749 (one
//! client policy).
//!
//! [`HttpClient`] wraps one [`reqwest::Client`] built from an [`HttpConfig`]:
//! rustls for TLS, a connect timeout, the proxy choice, and a
//! `verona/<version>` user agent. Verona builds its HTTP clients through this
//! policy. A client follows no redirect (#1300), because the next host could
//! get the request's body and headers, a key in `x-api-key` included. A
//! caller that needs redirects chooses a policy with
//! [`HttpClient::with_redirect_policy`], and code that must block uses
//! `BlockingHttpClient` (the `blocking` feature), but neither can drop the
//! policy's settings. `clippy.toml` bans reqwest's client constructors
//! everywhere else; a client that cannot take this policy, such as the
//! sandbox egress client, carries the `#[expect]` exception it describes. On
//! top of reqwest, [`HttpClient::execute`] adds two timeouts that fit
//! streaming model responses better than reqwest's own:
//!
//! - a *first-byte* timeout, from sending the request until the response
//!   headers arrive, and
//! - an *idle* timeout, which bounds the gap between two body chunks and
//!   resets after every chunk, so a long but live stream never times out.
//!
//! Every response and every status error carries the provider's request id
//! when one of [`HttpConfig::request_id_headers`] is present. A non-success
//! status becomes [`HttpError::Status`], with the `retry-after` hint and the
//! `x-should-retry` header already parsed, so [`crate::retry`] can classify it
//! through [`Retryable`].
//!
//! A success body is read whole only up to a limit the caller chooses
//! ([`HttpResponse::bytes_limited`] and [`HttpResponse::text_limited`]), which
//! fail with [`BodyError::TooLarge`] rather than buffer an unbounded body. A
//! streaming decoder reads [`HttpResponse::into_byte_stream`] instead.
//!
//! A client reads the wall-clock time from its [`Clock`]
//! ([`HttpClient::with_clock`], [`SystemClock`] by default), never from the
//! system directly. It measures a `retry-after` date and a rate-limit reset
//! time against that clock, so a test can fix the times it sees.

pub mod proxy;

use std::error::Error;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use futures::stream::BoxStream;
use http::header::{HeaderMap, HeaderName, HeaderValue, InvalidHeaderValue, LOCATION, RETRY_AFTER};
use http::{Method, StatusCode};

use self::proxy::ProxyVariableError;
use crate::adapter::Credentials;
use crate::ratelimit::{
    QuotaScope, RateLimitError, RateLimitKey, RateLimits, Reservation, TokenBudget,
};
use crate::retry::Retryable;
use verona_types::ProviderRequestId;
use verona_types::escape::Escaped;
use verona_types::secret::{ExposeSecret, Secret};
use verona_types::time::{Clock, SystemClock, Timestamp};

/// How an adapter sends a credential in an HTTP header (#755).
#[derive(Clone, Copy, Debug)]
pub enum CredentialHeader {
    /// Send the credential alone, for example in `x-api-key`.
    Raw,
    /// Prefix the credential with `Bearer ` for `Authorization`.
    Bearer,
}

/// Why a credential cannot be sent as a header. Neither case carries the value.
#[derive(Debug, thiserror::Error)]
pub enum CredentialHeaderError {
    /// Empty or whitespace-only credential.
    #[error("blank credential")]
    Blank,
    /// The credential contains a character forbidden in a header.
    #[error(transparent)]
    Invalid(#[from] InvalidHeaderValue),
}

impl CredentialHeader {
    /// Build a sensitive header, preserving the credential's exact text.
    ///
    /// # Errors
    ///
    /// Rejects blank credentials and values that cannot be sent in a header.
    pub fn build(self, secret: &Secret) -> Result<HeaderValue, CredentialHeaderError> {
        if secret.is_blank() {
            return Err(CredentialHeaderError::Blank);
        }
        let value = secret.expose_secret();
        let mut header = match self {
            Self::Raw => HeaderValue::from_str(value)?,
            Self::Bearer => HeaderValue::try_from(["Bearer ", value].concat())?,
        };
        header.set_sensitive(true);
        Ok(header)
    }
}

/// The user agent sent with every request: `verona/<crate version>`.
pub const USER_AGENT: &str = concat!("verona/", env!("CARGO_PKG_VERSION"));

/// Response headers that carry a provider's request id, in lookup order.
///
/// Anthropic sends `request-id`, OpenAI and most compatible servers send
/// `x-request-id`, Bedrock sends `x-amzn-requestid`, and Azure sends
/// `apim-request-id`.
pub const DEFAULT_REQUEST_ID_HEADERS: [&str; 4] = [
    "request-id",
    "x-request-id",
    "x-amzn-requestid",
    "apim-request-id",
];

/// Header some providers send to say whether a failed request may be retried.
pub const SHOULD_RETRY_HEADER: &str = "x-should-retry";

/// Header with a retry hint in milliseconds, preferred over `retry-after`.
pub const RETRY_AFTER_MS_HEADER: &str = "retry-after-ms";

/// How the client chooses a proxy.
#[derive(Debug, Clone, Default)]
pub enum ProxyConfig {
    /// Use `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and `NO_PROXY` from the
    /// environment (and the system proxy settings where the platform has
    /// them). A client connects to nothing while one of the first three holds
    /// an address that cannot be read ([`Self::check`]).
    #[default]
    Environment,
    /// Connect directly, ignoring the environment.
    Disabled,
    /// Send every request through the proxy at this address, which can hold a
    /// user name and a password. No client is built with an address that
    /// cannot be read ([`HttpError::ProxyAddress`]).
    Url(Secret),
}

/// Configuration for an [`HttpClient`].
///
/// The defaults suit streaming model APIs. Policy, such as a longer first-byte
/// timeout for a slow non-streaming endpoint, belongs to the caller.
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// Time allowed to establish a connection, including TLS.
    pub connect_timeout: Duration,
    /// Time allowed from sending a request until its response headers
    /// arrive. `None` waits forever.
    pub first_byte_timeout: Option<Duration>,
    /// Longest gap allowed between two chunks of a response body. The timer
    /// resets after every chunk. `None` waits forever.
    pub idle_timeout: Option<Duration>,
    /// How to choose a proxy.
    pub proxy: ProxyConfig,
    /// The `user-agent` header value.
    pub user_agent: String,
    /// Response headers to read the request id from, first match wins.
    pub request_id_headers: Vec<HeaderName>,
    /// The most bytes of an error response body to keep in
    /// [`HttpStatusError::body`].
    pub max_error_body_bytes: usize,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            first_byte_timeout: Some(Duration::from_secs(300)),
            idle_timeout: Some(Duration::from_secs(120)),
            proxy: ProxyConfig::Environment,
            user_agent: USER_AGENT.to_owned(),
            request_id_headers: DEFAULT_REQUEST_ID_HEADERS
                .iter()
                .map(|name| HeaderName::from_static(name))
                .collect(),
            max_error_body_bytes: 64 * 1024,
        }
    }
}

/// A non-success HTTP response, with the details retry and adapters need.
///
/// The fields hold what the server sent. The message shows the request id and
/// the body through [`Escaped::line`], so neither can add a line to it or
/// control a terminal (#1404). Classify by the fields, never by the message.
#[derive(Debug, Clone)]
pub struct HttpStatusError {
    /// The response status.
    pub status: StatusCode,
    /// The response headers, for adapters that read rate-limit headers. A
    /// redirect's `location` is marked sensitive, so `Debug` hides it.
    pub headers: HeaderMap,
    /// The provider's request id, if the response carried one.
    pub request_id: Option<ProviderRequestId>,
    /// The server's retry hint from `retry-after-ms` or `retry-after`.
    pub retry_after: Option<Duration>,
    /// The `x-should-retry` header, when the server sent `true` or `false`.
    pub should_retry: Option<bool>,
    /// The response body, cut to [`HttpConfig::max_error_body_bytes`] and
    /// decoded lossily as UTF-8. Empty for a redirect, whose body can quote
    /// the target and any secret in its query.
    pub body: String,
}

impl fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {}", self.status)?;
        if let Some(id) = &self.request_id {
            write!(f, " (request id {})", Escaped::line(id))?;
        }
        if !self.body.is_empty() {
            write!(f, ": {}", Escaped::line(&self.body))?;
        }
        Ok(())
    }
}

/// An error from sending a request or reading its response.
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    /// A local quota prevented dispatch within the configured admission budget.
    #[error(transparent)]
    Admission(#[from] RateLimitError),
    /// The client could not be built from its configuration.
    #[error("invalid HTTP client configuration")]
    Config(#[source] reqwest::Error),
    /// The address in [`ProxyConfig::Url`] cannot be read, so no client was
    /// built. This has no part of the address and no source, which could quote
    /// it with its password.
    #[error(
        "cannot read the proxy address in the HTTP client's configuration; use an address such \
         as http://proxy.example:3128, with `/`, `?` and `#` percent-encoded in a user name or \
         password"
    )]
    ProxyAddress,
    /// The request could not be built, for example because of a bad URL.
    #[error("invalid HTTP request")]
    Request(#[source] reqwest::Error),
    /// The client uses the proxy variables of the environment and cannot read
    /// one, so it did not connect. Nothing was sent.
    #[error(transparent)]
    Proxy(#[from] ProxyVariableError),
    /// The connection could not be established.
    #[error("could not connect")]
    Connect(#[source] reqwest::Error),
    /// No response headers arrived within the first-byte timeout.
    #[error("no response within {after:?}")]
    FirstByteTimeout {
        /// The timeout that elapsed.
        after: Duration,
    },
    /// The response body went quiet for longer than the idle timeout.
    #[error("response stalled for {after:?}")]
    IdleTimeout {
        /// The timeout that elapsed.
        after: Duration,
        /// The provider's request id, if the response carried one.
        request_id: Option<ProviderRequestId>,
    },
    /// The server answered with a non-success status.
    #[error("{0}")]
    Status(Box<HttpStatusError>),
    /// The connection failed after it was established, or the body could
    /// not be read.
    #[error("HTTP transport error")]
    Transport {
        /// The underlying error.
        #[source]
        source: reqwest::Error,
        /// The provider's request id, if a response had arrived.
        request_id: Option<ProviderRequestId>,
    },
}

impl HttpError {
    /// The provider's request id, when the failure happened after a response
    /// arrived and the response carried one.
    #[must_use]
    pub fn request_id(&self) -> Option<&ProviderRequestId> {
        match self {
            Self::Status(status) => status.request_id.as_ref(),
            Self::IdleTimeout { request_id, .. } | Self::Transport { request_id, .. } => {
                request_id.as_ref()
            }
            Self::Admission(_)
            | Self::Config(_)
            | Self::ProxyAddress
            | Self::Request(_)
            | Self::Proxy(_)
            | Self::Connect(_)
            | Self::FirstByteTimeout { .. } => None,
        }
    }

    /// The response status, for [`HttpError::Status`].
    #[must_use]
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Status(status) => Some(status.status),
            _ => None,
        }
    }

    fn from_send(error: reqwest::Error) -> Self {
        if let Some(refused) = ProxyVariableError::find(&error) {
            Self::Proxy(refused.clone())
        } else if error.is_builder() {
            Self::Request(error)
        } else if error.is_connect() {
            Self::Connect(error)
        } else {
            Self::Transport {
                source: error,
                request_id: None,
            }
        }
    }
}

/// Whether the operating system refused the connection.
#[must_use]
pub fn is_refused(error: &reqwest::Error) -> bool {
    let mut cause = error.source();
    while let Some(error) = cause {
        if let Some(error) = error.downcast_ref::<io::Error>() {
            return error.kind() == io::ErrorKind::ConnectionRefused;
        }
        cause = error.source();
    }
    false
}

/// An error from reading a whole response body within a size limit, as
/// [`HttpResponse::bytes_limited`] and [`HttpResponse::text_limited`] do.
#[derive(Debug, thiserror::Error)]
pub enum BodyError {
    /// The body is longer than the limit. Reading stopped before the body
    /// went past it: at once if the response's `content-length` declared a
    /// longer body, or else at the first chunk that would have crossed it.
    #[error("response body exceeds {limit} bytes")]
    TooLarge {
        /// The limit, in bytes.
        limit: usize,
    },
    /// The body could not be read: [`HttpError::IdleTimeout`] or
    /// [`HttpError::Transport`].
    #[error(transparent)]
    Read(#[from] HttpError),
}

/// Whether a status is worth retrying when the server gives no
/// `x-should-retry` header: 408, 409, 429, and every 5xx except 501 and 505.
/// This includes Anthropic's 529 (overloaded).
///
/// [`ProviderError::from_status`](crate::error::ProviderError::from_status)
/// follows this rule, so a model call and a plain request retry the same
/// statuses.
#[must_use]
pub fn is_retryable_status(status: StatusCode) -> bool {
    match status.as_u16() {
        408 | 409 | 429 => true,
        501 | 505 => false,
        code => (500..600).contains(&code),
    }
}

impl Retryable for HttpError {
    fn is_retryable(&self) -> bool {
        match self {
            Self::Admission(_)
            | Self::Config(_)
            | Self::ProxyAddress
            | Self::Request(_)
            | Self::Proxy(_) => false,
            Self::Connect(_)
            | Self::FirstByteTimeout { .. }
            | Self::IdleTimeout { .. }
            | Self::Transport { .. } => true,
            // Sent again, the request gets the same redirect, whatever
            // `x-should-retry` says.
            Self::Status(status) if status.status.is_redirection() => false,
            Self::Status(status) => status
                .should_retry
                .unwrap_or_else(|| is_retryable_status(status.status)),
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Status(status) => status.retry_after,
            _ => None,
        }
    }
}

/// Applies Verona's client policy to a reqwest builder, async or blocking:
/// rustls, the connect timeout, the user agent and the proxy choice from an
/// [`HttpConfig`]. It runs after the caller's own settings, so they cannot
/// drop or override it. Evaluates to the builder, or returns
/// [`HttpError::ProxyAddress`] from the enclosing function for a proxy address
/// that cannot be read. An unreadable proxy variable is no error yet. The
/// client then refuses each connection with a [`ProxyVariableError`].
macro_rules! client_policy {
    ($builder:expr, $config:expr) => {{
        let config: &HttpConfig = $config;
        let builder = $builder
            .tls_backend_rustls()
            .connect_timeout(config.connect_timeout)
            .user_agent(config.user_agent.as_str());
        match &config.proxy {
            ProxyConfig::Environment => match config.proxy.check() {
                Ok(()) => builder,
                // Without the proxy, whose address could hold a part of a
                // password (#1504). `Debug` of the client would show it.
                Err(error) => builder.no_proxy().connector_layer(proxy::refuse(error)),
            },
            ProxyConfig::Disabled => builder.no_proxy(),
            ProxyConfig::Url(address) => {
                builder.proxy(proxy::from_address(address).ok_or(HttpError::ProxyAddress)?)
            }
        }
    }};
}

/// The HTTP client shared by every provider adapter.
///
/// Cloning is cheap and shares the connection pool and the clock.
#[derive(Debug, Clone)]
pub struct HttpClient {
    inner: reqwest::Client,
    config: Arc<HttpConfig>,
    rate_limits: RateLimits,
    clock: Arc<dyn Clock>,
}

impl HttpClient {
    /// Builds a client from `config` that follows no redirect: a 3xx
    /// response is an [`HttpError::Status`], which is not retried.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::ProxyAddress`] if the address in
    /// [`ProxyConfig::Url`] cannot be read, and [`HttpError::Config`] if
    /// reqwest rejects the configuration, for example the user agent.
    pub fn new(config: HttpConfig) -> Result<Self, HttpError> {
        Self::with_redirect_policy(config, reqwest::redirect::Policy::none())
    }

    /// Builds a client from `config` that follows redirects as `redirects`
    /// decides. Say at the call why the request needs them.
    ///
    /// On a redirect to another host reqwest removes `Authorization` but
    /// keeps other headers, such as `x-api-key`. A 307 or 308 also sends the
    /// body on. So use this only for requests that carry nothing secret, or
    /// with a policy that checks each target.
    ///
    /// The redirect policy is the only reqwest setting a caller chooses here.
    /// The TLS backend, connect timeout, user agent and proxy still come from
    /// `config`.
    ///
    /// # Errors
    ///
    /// As for [`Self::new`].
    #[expect(
        clippy::disallowed_methods,
        reason = "HttpClient is where reqwest clients are built; it applies the connect timeout, user agent and proxy settings"
    )]
    pub fn with_redirect_policy(
        config: HttpConfig,
        redirects: reqwest::redirect::Policy,
    ) -> Result<Self, HttpError> {
        Self::build(config, reqwest::Client::builder().redirect(redirects))
    }

    /// Build a client that never follows redirects or silently retries sends.
    /// Use this for pinned destinations with a caller-managed attempt budget.
    ///
    /// # Errors
    /// As for [`Self::new`].
    #[expect(
        clippy::disallowed_methods,
        reason = "HttpClient is where reqwest clients are built; it applies the connect timeout, user agent and proxy settings"
    )]
    pub fn single_request(config: HttpConfig) -> Result<Self, HttpError> {
        Self::single_request_with(config, reqwest::Client::builder())
    }

    pub(super) fn single_request_with(
        config: HttpConfig,
        builder: reqwest::ClientBuilder,
    ) -> Result<Self, HttpError> {
        Self::build(
            config,
            builder
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never()),
        )
    }

    fn build(config: HttpConfig, builder: reqwest::ClientBuilder) -> Result<Self, HttpError> {
        let inner = client_policy!(builder, &config)
            .build()
            .map_err(HttpError::Config)?;
        Ok(Self {
            inner,
            config: Arc::new(config),
            rate_limits: RateLimits::shared(),
            clock: Arc::new(SystemClock),
        })
    }

    /// Reads the wall-clock time from `clock` instead of the system's. The
    /// client measures a `retry-after` date and a rate-limit reset time
    /// against it.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The clock this client reads the wall-clock time from.
    #[must_use]
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Uses an explicit admission registry for model calls. Clients that
    /// share this registry share queues and learned provider quotas.
    #[must_use]
    pub fn with_rate_limits(mut self, limits: RateLimits) -> Self {
        self.rate_limits = limits;
        self
    }

    /// Admits a model request under its quota scope and credential limits,
    /// then observes quota headers before reading a success or error body.
    /// The first-byte timeout starts after admission.
    ///
    /// Requests with the same [`QuotaScope`], URL origin and credential
    /// share one queue and one set of learned limits (see [`RateLimitKey`]).
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::Admission`] if local admission fails, or the
    /// transport errors documented on [`Self::execute`].
    pub async fn execute_model(
        &self,
        request: reqwest::Request,
        quota: QuotaScope,
        credentials: Credentials,
        budget: TokenBudget,
    ) -> Result<HttpResponse, HttpError> {
        let key = RateLimitKey::new(quota, request.url(), &credentials);
        drop(credentials);
        let reservation = self.rate_limits.acquire(key, budget).await?;
        self.execute_inner(request, Some(reservation)).await
    }

    /// The shared queues for model calls, including turns sent over an
    /// upgraded WebSocket instead of through `execute_model`.
    #[must_use]
    pub fn rate_limits(&self) -> &RateLimits {
        &self.rate_limits
    }

    /// The configuration this client was built from.
    #[must_use]
    pub fn config(&self) -> &HttpConfig {
        &self.config
    }

    /// The underlying reqwest client, for requests that need no Verona
    /// handling.
    #[must_use]
    pub fn reqwest(&self) -> &reqwest::Client {
        &self.inner
    }

    /// Starts a request to build and pass to [`HttpClient::send`].
    pub fn request(&self, method: Method, url: impl reqwest::IntoUrl) -> reqwest::RequestBuilder {
        self.inner.request(method, url)
    }

    /// Starts a `POST` request, the usual shape of a model call.
    pub fn post(&self, url: impl reqwest::IntoUrl) -> reqwest::RequestBuilder {
        self.inner.post(url)
    }

    /// Builds and sends `request`, applying the first-byte timeout.
    ///
    /// # Errors
    ///
    /// See [`HttpClient::execute`]. A request that fails to build returns
    /// [`HttpError::Request`].
    pub async fn send(&self, request: reqwest::RequestBuilder) -> Result<HttpResponse, HttpError> {
        let request = request.build().map_err(HttpError::Request)?;
        self.execute(request).await
    }

    /// Sends `request` and waits for its response headers.
    ///
    /// A non-success status reads the error body (up to
    /// [`HttpConfig::max_error_body_bytes`]) and returns it as
    /// [`HttpError::Status`].
    ///
    /// # Errors
    ///
    /// [`HttpError::Proxy`] if the client cannot read a proxy variable,
    /// [`HttpError::Connect`] if no connection could be made,
    /// [`HttpError::FirstByteTimeout`] if the headers did not arrive in time,
    /// [`HttpError::Status`] for a non-success status, and
    /// [`HttpError::Transport`] for other failures.
    pub async fn execute(&self, request: reqwest::Request) -> Result<HttpResponse, HttpError> {
        self.execute_inner(request, None).await
    }

    async fn execute_inner(
        &self,
        request: reqwest::Request,
        reservation: Option<Reservation>,
    ) -> Result<HttpResponse, HttpError> {
        let send = self.inner.execute(request);
        let response = match self.config.first_byte_timeout {
            #[expect(
                clippy::map_err_ignore,
                reason = "a timeout's error says only that it passed, which FirstByteTimeout says with its length"
            )]
            Some(after) => tokio::time::timeout(after, send)
                .await
                .map_err(|_| HttpError::FirstByteTimeout { after })?,
            None => send.await,
        }
        .map_err(HttpError::from_send)?;

        if let Some(reservation) = reservation {
            reservation.observe(response.status(), response.headers(), self.clock.now());
        }
        let request_id = find_request_id(response.headers(), &self.config.request_id_headers);
        let response = HttpResponse {
            inner: response,
            request_id,
            idle_timeout: self.config.idle_timeout,
        };
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(response
                .into_status_error(self.config.max_error_body_bytes, self.clock.as_ref())
                .await)
        }
    }
}

/// A blocking HTTP client with the same policy as [`HttpClient`]: rustls, the
/// connect timeout, the user agent and the proxy choice from its
/// [`HttpConfig`].
///
/// Use it only where an interface is synchronous, such as
/// `oauth2::SyncHttpClient`. It has no [`HttpClient::execute`], so the
/// config's first-byte and idle timeouts, request id headers and error body
/// limit do not apply. A blocking call cannot be cancelled by dropping a
/// future either, so the caller sets a total timeout instead, which
/// [`Self::request`] applies to each request. Requires the `blocking`
/// feature.
///
/// Build and use it outside an async runtime, or on a blocking worker such
/// as `tokio::task::spawn_blocking`: reqwest's blocking client panics when it
/// blocks an async runtime thread.
///
/// Cloning is cheap and shares the connection pool.
#[cfg(feature = "blocking")]
#[derive(Debug, Clone)]
pub struct BlockingHttpClient {
    inner: reqwest::blocking::Client,
    config: Arc<HttpConfig>,
    timeout: Duration,
}

#[cfg(feature = "blocking")]
impl BlockingHttpClient {
    /// Builds a blocking client from `config` that follows redirects as
    /// `redirects` decides and gives each request at most `timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError::ProxyAddress`] if the address in
    /// [`ProxyConfig::Url`] cannot be read, and [`HttpError::Config`] if
    /// reqwest rejects the configuration, for example the user agent.
    #[expect(
        clippy::disallowed_methods,
        reason = "BlockingHttpClient is where blocking reqwest clients are built; it applies the connect timeout, user agent and proxy settings"
    )]
    pub fn new(
        config: HttpConfig,
        redirects: reqwest::redirect::Policy,
        timeout: Duration,
    ) -> Result<Self, HttpError> {
        let builder = reqwest::blocking::Client::builder()
            .redirect(redirects)
            .timeout(timeout);
        let inner = client_policy!(builder, &config)
            .build()
            .map_err(HttpError::Config)?;
        Ok(Self {
            inner,
            config: Arc::new(config),
            timeout,
        })
    }

    /// The configuration this client was built from.
    #[must_use]
    pub fn config(&self) -> &HttpConfig {
        &self.config
    }

    /// The total time allowed for each request.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Starts a request that must finish, from connecting until its body has
    /// been read, within [`Self::timeout`].
    pub fn request(
        &self,
        method: Method,
        url: impl reqwest::IntoUrl,
    ) -> reqwest::blocking::RequestBuilder {
        self.inner.request(method, url).timeout(self.timeout)
    }

    /// The underlying reqwest client. A request started here rather than with
    /// [`Self::request`] gets [`Self::timeout`] for each wait instead of in
    /// total: once for the response headers, then again for each body read.
    #[must_use]
    pub fn reqwest(&self) -> &reqwest::blocking::Client {
        &self.inner
    }
}

/// A successful response whose body has not been read yet.
#[derive(Debug)]
pub struct HttpResponse {
    inner: reqwest::Response,
    request_id: Option<ProviderRequestId>,
    idle_timeout: Option<Duration>,
}

/// A response body as a stream of chunks, with the idle timeout applied.
pub type ByteStream = BoxStream<'static, Result<Bytes, HttpError>>;

impl HttpResponse {
    /// The response status.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.inner.status()
    }

    /// The response headers.
    #[must_use]
    pub fn headers(&self) -> &HeaderMap {
        self.inner.headers()
    }

    /// The provider's request id, if the response carried one.
    #[must_use]
    pub fn request_id(&self) -> Option<&ProviderRequestId> {
        self.request_id.as_ref()
    }

    /// The body as a stream of chunks. Each chunk must arrive within the
    /// idle timeout of the previous one; the stream ends after the first
    /// error.
    pub fn into_byte_stream(self) -> ByteStream {
        let state = Some((self.inner, self.request_id, self.idle_timeout));
        futures::stream::unfold(state, |state| async move {
            let (mut inner, request_id, idle_timeout) = state?;
            let next = match idle_timeout {
                Some(after) => match tokio::time::timeout(after, inner.chunk()).await {
                    Ok(next) => next,
                    Err(_) => {
                        return Some((Err(HttpError::IdleTimeout { after, request_id }), None));
                    }
                },
                None => inner.chunk().await,
            };
            match next {
                Ok(Some(chunk)) => Some((Ok(chunk), Some((inner, request_id, idle_timeout)))),
                Ok(None) => None,
                Err(source) => Some((Err(HttpError::Transport { source, request_id }), None)),
            }
        })
        .boxed()
    }

    /// Reads the whole body, at most `max` bytes of it, applying the idle
    /// timeout between chunks.
    ///
    /// A response whose `content-length` declares a longer body fails before
    /// any of it is read. Otherwise reading stops at the first chunk that
    /// would take the body past `max`, so no more than `max` bytes are ever
    /// held.
    ///
    /// # Errors
    ///
    /// [`BodyError::TooLarge`] if the body is longer than `max` bytes, and
    /// [`BodyError::Read`] with [`HttpError::IdleTimeout`] or
    /// [`HttpError::Transport`] if it could not be read.
    pub async fn bytes_limited(self, max: usize) -> Result<Bytes, BodyError> {
        if self
            .inner
            .content_length()
            .is_some_and(|declared| !usize::try_from(declared).is_ok_and(|n| n <= max))
        {
            return Err(BodyError::TooLarge { limit: max });
        }
        collect_limited(self.into_byte_stream(), max).await
    }

    /// Reads the whole body as [`Self::bytes_limited`] does, then decodes it
    /// as UTF-8, replacing invalid sequences.
    ///
    /// # Errors
    ///
    /// As for [`Self::bytes_limited`]. The limit counts bytes as received,
    /// before decoding.
    pub async fn text_limited(self, max: usize) -> Result<String, BodyError> {
        let body = self.bytes_limited(max).await?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    /// The underlying reqwest response, without the idle timeout.
    #[must_use]
    pub fn into_inner(self) -> reqwest::Response {
        self.inner
    }

    async fn into_status_error(mut self, max_body: usize, clock: &dyn Clock) -> HttpError {
        let status = self.inner.status();
        let mut headers = self.inner.headers().clone();
        let mut body = Vec::new();
        // The target's query can hold a secret, and a redirect's body usually
        // quotes the target.
        let max_body = if status.is_redirection() {
            if let Some(target) = headers.get_mut(LOCATION) {
                target.set_sensitive(true);
            }
            0
        } else {
            max_body
        };
        // A body that fails or stalls part way still leaves the status, which
        // is what matters for classification, so read errors end the body.
        while body.len() < max_body {
            let next = match self.idle_timeout {
                Some(after) => tokio::time::timeout(after, self.inner.chunk())
                    .await
                    .unwrap_or(Ok(None)),
                None => self.inner.chunk().await,
            };
            match next {
                Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                Ok(None) | Err(_) => break,
            }
        }
        body.truncate(max_body);
        HttpError::Status(Box::new(HttpStatusError {
            status,
            retry_after: parse_retry_after(&headers, clock.now()),
            should_retry: parse_should_retry(&headers),
            request_id: self.request_id,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        }))
    }
}

/// Collects `chunks` into one body, failing at the first chunk that would
/// take it past `max` bytes, before that chunk is copied or another is read.
async fn collect_limited(mut chunks: ByteStream, max: usize) -> Result<Bytes, BodyError> {
    let mut body = BytesMut::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
        if !fits(body.len(), chunk.len(), max) {
            return Err(BodyError::TooLarge { limit: max });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body.freeze())
}

/// Whether `chunk` more bytes fit after `held` within `max`. The sum is
/// checked, so a length near `usize::MAX` cannot wrap it below the limit.
fn fits(held: usize, chunk: usize, max: usize) -> bool {
    held.checked_add(chunk).is_some_and(|total| total <= max)
}

/// The provider's request id: the first of `names` present in `headers`.
#[must_use]
pub fn find_request_id(headers: &HeaderMap, names: &[HeaderName]) -> Option<ProviderRequestId> {
    names
        .iter()
        .filter_map(|name| headers.get(name))
        .find_map(|value| value.to_str().ok())
        .map(ProviderRequestId::from)
}

/// The `x-should-retry` header as a boolean, if it says `true` or `false`.
#[must_use]
pub fn parse_should_retry(headers: &HeaderMap) -> Option<bool> {
    let value = headers.get(SHOULD_RETRY_HEADER)?.to_str().ok()?.trim();
    if value.eq_ignore_ascii_case("true") {
        Some(true)
    } else if value.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

/// The server's retry hint, relative to `now`.
///
/// `retry-after-ms` (milliseconds) wins over `retry-after`, which may hold
/// seconds or an HTTP date. A date is measured from `now`, and a date that
/// is not after `now` means "retry now". Values that do not parse are
/// ignored.
#[must_use]
pub fn parse_retry_after(headers: &HeaderMap, now: Timestamp) -> Option<Duration> {
    let millis = headers
        .get(RETRY_AFTER_MS_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .and_then(|ms| Duration::try_from_secs_f64(ms / 1000.0).ok());
    if millis.is_some() {
        return millis;
    }
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = parse_http_date(value)?;
    Some(at.saturating_duration_since(now))
}

/// Parses an IMF-fixdate such as `Sun, 06 Nov 1994 08:49:37 GMT`, the only
/// date format RFC 9110 requires senders to use. A date before 1970 does
/// not parse.
fn parse_http_date(value: &str) -> Option<Timestamp> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (_weekday, rest) = value.split_once(", ")?;
    let mut parts = rest.split(' ');
    let day: u32 = parts.next()?.parse().ok()?;
    let month = parts.next()?;
    let month = u32::try_from(MONTHS.iter().position(|m| *m == month)? + 1).ok()?;
    let year = parts.next()?;
    // IMF-fixdate years are exactly four digits, which also keeps the date
    // arithmetic below far from overflow.
    if year.len() != 4 {
        return None;
    }
    let year: i64 = year.parse().ok()?;
    let mut clock = parts.next()?.split(':');
    let hour: u64 = clock.next()?.parse().ok()?;
    let minute: u64 = clock.next()?.parse().ok()?;
    let second: u64 = clock.next()?.parse().ok()?;
    if parts.next()? != "GMT" || parts.next().is_some() || clock.next().is_some() {
        return None;
    }
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = u64::try_from(days_from_civil(year, month, day)).ok()?;
    let secs = days * 86_400 + hour * 3_600 + minute * 60 + second;
    Some(Timestamp::from_unix_secs(i64::try_from(secs).ok()?))
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let shifted_month = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_headers_are_sensitive_and_preserve_nonblank_bytes() {
        let secret = Secret::new(" sample-token ");
        for (kind, expected) in [
            (CredentialHeader::Raw, " sample-token "),
            (CredentialHeader::Bearer, "Bearer  sample-token "),
        ] {
            let header = kind.build(&secret).unwrap();
            assert_eq!(header.as_bytes(), expected.as_bytes());
            assert!(header.is_sensitive());
            assert!(!format!("{header:?}").contains("sample-token"));
            for blank in ["", " \t"] {
                assert!(matches!(
                    kind.build(&Secret::new(blank)),
                    Err(CredentialHeaderError::Blank)
                ));
            }
            let error = kind.build(&Secret::new("sample-token\n")).unwrap_err();
            assert!(matches!(error, CredentialHeaderError::Invalid(_)));
            assert!(!format!("{error} {error:?}").contains("sample-token"));
        }
    }

    /// Any time will do where a hint holds no date.
    const NOW: Timestamp = Timestamp::from_millis(1_765_000_000_000);

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn user_agent_names_verona_and_version() {
        assert_eq!(USER_AGENT, format!("verona/{}", env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn retry_after_seconds() {
        let h = headers(&[("retry-after", "7")]);
        assert_eq!(parse_retry_after(&h, NOW), Some(Duration::from_secs(7)));
    }

    #[test]
    fn retry_after_ms_wins() {
        let h = headers(&[("retry-after", "7"), ("retry-after-ms", "1500")]);
        assert_eq!(
            parse_retry_after(&h, NOW),
            Some(Duration::from_millis(1500))
        );
    }

    #[test]
    fn retry_after_http_date() {
        let h = headers(&[("retry-after", "Sun, 06 Nov 1994 08:49:37 GMT")]);
        let now = Timestamp::from_unix_secs(784_111_777 - 30);
        assert_eq!(parse_retry_after(&h, now), Some(Duration::from_secs(30)));
        let part = Timestamp::from_millis(784_111_777_000 - 1_250);
        assert_eq!(
            parse_retry_after(&h, part),
            Some(Duration::from_millis(1_250))
        );
        let at = Timestamp::from_unix_secs(784_111_777);
        assert_eq!(parse_retry_after(&h, at), Some(Duration::ZERO));
        let later = Timestamp::from_unix_secs(784_111_777 + 30);
        assert_eq!(parse_retry_after(&h, later), Some(Duration::ZERO));
        assert_eq!(
            parse_retry_after(&h, Timestamp::MIN),
            Some(Duration::from_millis(
                784_111_777_000 + i64::MIN.unsigned_abs()
            ))
        );
        assert_eq!(parse_retry_after(&h, Timestamp::MAX), Some(Duration::ZERO));
    }

    #[test]
    fn retry_after_garbage_is_ignored() {
        for value in [
            "soon",
            "-3",
            "Sun, 32 Nov 1994 08:49:37 GMT",
            "Thu, 01 Jan 1000000000000 00:00:00 GMT",
            "Thu, 01 Jan -9999999999999999 00:00:00 GMT",
            "Thu, 01 Jan 1969 00:00:00 GMT",
            "",
        ] {
            let mut h = HeaderMap::new();
            h.insert(RETRY_AFTER, HeaderValue::from_str(value).expect("valid"));
            assert_eq!(parse_retry_after(&h, NOW), None, "{value}");
        }
    }

    #[test]
    fn http_date_matches_known_epoch_seconds() {
        let at = parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT").expect("parses");
        assert_eq!(at, Timestamp::UNIX_EPOCH);
        let at = parse_http_date("Thu, 10 Dec 2026 18:00:00 GMT").expect("parses");
        assert_eq!(
            at.saturating_duration_since(Timestamp::UNIX_EPOCH),
            Duration::from_hours(499_146)
        );
        let at = parse_http_date("Fri, 31 Dec 9999 23:59:59 GMT").expect("parses");
        assert_eq!(at, Timestamp::from_unix_secs(253_402_300_799));
    }

    #[test]
    fn should_retry_header() {
        assert_eq!(
            parse_should_retry(&headers(&[("x-should-retry", "true")])),
            Some(true)
        );
        assert_eq!(
            parse_should_retry(&headers(&[("x-should-retry", "False")])),
            Some(false)
        );
        assert_eq!(
            parse_should_retry(&headers(&[("x-should-retry", "maybe")])),
            None
        );
        assert_eq!(parse_should_retry(&HeaderMap::new()), None);
    }

    #[test]
    fn request_id_first_match_wins() {
        let names = HttpConfig::default().request_id_headers;
        let h = headers(&[("x-request-id", "b"), ("request-id", "a")]);
        assert_eq!(find_request_id(&h, &names), Some("a".into()));
        let h = headers(&[("x-amzn-requestid", "c")]);
        assert_eq!(find_request_id(&h, &names), Some("c".into()));
        assert_eq!(find_request_id(&HeaderMap::new(), &names), None);
    }

    #[test]
    fn status_classification() {
        for code in [408, 409, 429, 500, 502, 503, 504, 529] {
            assert!(
                is_retryable_status(StatusCode::from_u16(code).expect("valid")),
                "{code}"
            );
        }
        for code in [400, 401, 403, 404, 413, 422, 501, 505] {
            assert!(
                !is_retryable_status(StatusCode::from_u16(code).expect("valid")),
                "{code}"
            );
        }
    }

    #[test]
    fn should_retry_header_overrides_status() {
        let error = |status: u16, should_retry| {
            HttpError::Status(Box::new(HttpStatusError {
                status: StatusCode::from_u16(status).expect("valid"),
                headers: HeaderMap::new(),
                request_id: None,
                retry_after: None,
                should_retry,
                body: String::new(),
            }))
        };
        assert!(error(503, None).is_retryable());
        assert!(!error(503, Some(false)).is_retryable());
        assert!(error(400, Some(true)).is_retryable());
    }

    #[test]
    fn the_message_of_a_status_error_escapes_what_the_server_sent() {
        let body = "é\u{1b}[2J\u{202e}\r\n\tForged line";
        let error = HttpError::Status(Box::new(HttpStatusError {
            status: StatusCode::NOT_FOUND,
            headers: HeaderMap::new(),
            request_id: Some("req\t1".into()),
            retry_after: None,
            should_retry: None,
            body: body.to_owned(),
        }));
        assert_eq!(
            error.to_string(),
            r"HTTP 404 Not Found (request id req\t1): é\u001B[2J\u202E\r\n\tForged line"
        );
        // An adapter classifies the response by its fields.
        assert_eq!(error.request_id(), Some(&"req\t1".into()));
        assert!(matches!(&error, HttpError::Status(response) if response.body == body));
    }

    #[test]
    fn fits_counts_to_the_limit_without_overflowing() {
        // At the limit, in one chunk or after earlier ones.
        assert!(fits(0, 16, 16));
        assert!(fits(15, 1, 16));
        assert!(fits(16, 0, 16));
        assert!(fits(0, usize::MAX, usize::MAX));
        // One byte over.
        assert!(!fits(0, 17, 16));
        assert!(!fits(16, 1, 16));
        assert!(!fits(usize::MAX, 1, usize::MAX));
        // A chunk whose length overflows the sum: unchecked, `2 + usize::MAX`
        // wraps to 1, under the limit.
        assert!(!fits(2, usize::MAX, 16));
        assert!(!fits(1, usize::MAX, usize::MAX));
    }

    proptest::proptest! {
        #[test]
        fn fits_agrees_with_wide_arithmetic(held: usize, chunk: usize, max: usize) {
            let wide = |n: usize| u128::try_from(n).expect("usize fits in u128");
            proptest::prop_assert_eq!(fits(held, chunk, max), wide(held) + wide(chunk) <= wide(max));
        }

        #[test]
        fn collect_limited_keeps_whole_bodies_up_to_the_limit(
            sizes in proptest::collection::vec(0..64_usize, 0..8),
            max in 0..256_usize,
        ) {
            let parts: Vec<Bytes> = (0_u8..)
                .zip(&sizes)
                .map(|(fill, &size)| Bytes::from(vec![fill; size]))
                .collect();
            let stream = futures::stream::iter(parts.clone().into_iter().map(Ok)).boxed();
            let result = futures::executor::block_on(collect_limited(stream, max));
            if sizes.iter().sum::<usize>() <= max {
                proptest::prop_assert_eq!(result.expect("within the limit"), parts.concat());
            } else {
                let refused = matches!(result, Err(BodyError::TooLarge { limit }) if limit == max);
                proptest::prop_assert!(refused, "{:?}", result);
            }
        }
    }

    fn chunks(parts: &[&'static [u8]]) -> ByteStream {
        let parts: Vec<_> = parts
            .iter()
            .map(|part| Ok(Bytes::from_static(part)))
            .collect();
        futures::stream::iter(parts).boxed()
    }

    #[tokio::test]
    async fn collect_limited_takes_the_limit_and_refuses_one_byte_more() {
        let body = collect_limited(chunks(&[b"abc", b"", b"de"]), 5)
            .await
            .unwrap();
        assert_eq!(&body[..], b"abcde");
        let error = collect_limited(chunks(&[b"abc", b"def"]), 5)
            .await
            .unwrap_err();
        assert!(
            matches!(error, BodyError::TooLarge { limit: 5 }),
            "{error:?}"
        );
        assert_eq!(error.to_string(), "response body exceeds 5 bytes");

        assert!(collect_limited(chunks(&[]), 0).await.unwrap().is_empty());
        assert!(matches!(
            collect_limited(chunks(&[b"x"]), 0).await,
            Err(BodyError::TooLarge { limit: 0 })
        ));
    }

    #[tokio::test]
    async fn collect_limited_stops_at_the_chunk_that_crosses_the_limit() {
        let stalled = || HttpError::IdleTimeout {
            after: Duration::from_secs(1),
            request_id: Some("req_1".into()),
        };
        // The read error after the oversized chunk is never reached.
        let stream = futures::stream::iter([Ok(Bytes::from_static(b"abcdef")), Err(stalled())]);
        assert!(matches!(
            collect_limited(stream.boxed(), 5).await,
            Err(BodyError::TooLarge { limit: 5 })
        ));
        // A read error within the limit is reported as one.
        let stream = futures::stream::iter([Ok(Bytes::from_static(b"abc")), Err(stalled())]);
        let error = collect_limited(stream.boxed(), 5).await.unwrap_err();
        let BodyError::Read(error) = error else {
            panic!("expected a read error, got {error:?}");
        };
        assert!(matches!(error, HttpError::IdleTimeout { .. }), "{error:?}");
        assert_eq!(error.request_id(), Some(&"req_1".into()));
    }

    #[test]
    fn builds_with_each_proxy_mode() {
        for proxy in [
            ProxyConfig::Environment,
            ProxyConfig::Disabled,
            ProxyConfig::Url("http://127.0.0.1:9".into()),
        ] {
            let config = HttpConfig {
                proxy,
                ..HttpConfig::default()
            };
            HttpClient::new(config).expect("client builds");
        }
    }

    /// A loopback server that answers one request with a redirect, and the
    /// request head it read.
    #[expect(
        clippy::disallowed_methods,
        reason = "the server thread answers one request, reports it and ends"
    )]
    fn redirecting_server() -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/start", listener.local_addr().expect("address"));
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut head = Vec::new();
            let mut buf = [0_u8; 1024];
            while !head.ends_with(b"\r\n\r\n") {
                let read = stream.read(&mut buf).expect("read request");
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&buf[..read]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 302 Found\r\nlocation: /elsewhere\r\n\
                      content-length: 0\r\nconnection: close\r\n\r\n",
                )
                .expect("write response");
            send.send(String::from_utf8_lossy(&head).into_owned())
                .expect("report request");
        });
        (url, receive)
    }

    fn user_agent_of(head: &str) -> Option<&str> {
        head.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("user-agent")
                .then_some(value.trim())
        })
    }

    #[tokio::test]
    async fn a_callers_redirect_policy_keeps_the_client_policy() {
        let (url, request) = redirecting_server();
        let config = HttpConfig {
            connect_timeout: Duration::from_secs(3),
            proxy: ProxyConfig::Disabled,
            ..HttpConfig::default()
        };
        let client =
            HttpClient::with_redirect_policy(config, reqwest::redirect::Policy::none()).unwrap();
        assert_eq!(client.config().connect_timeout, Duration::from_secs(3));

        let response = client.reqwest().get(&url).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        let head = request.recv().unwrap();
        assert_eq!(user_agent_of(&head), Some(USER_AGENT), "{head}");
    }

    #[cfg(feature = "blocking")]
    #[test]
    fn the_blocking_client_applies_the_same_policy() {
        for proxy in [
            ProxyConfig::Environment,
            ProxyConfig::Disabled,
            ProxyConfig::Url("http://127.0.0.1:9".into()),
        ] {
            let config = HttpConfig {
                proxy,
                ..HttpConfig::default()
            };
            let redirects = reqwest::redirect::Policy::none();
            BlockingHttpClient::new(config, redirects, Duration::from_secs(5))
                .expect("client builds");
        }

        let (url, request) = redirecting_server();
        let config = HttpConfig {
            connect_timeout: Duration::from_secs(3),
            proxy: ProxyConfig::Disabled,
            ..HttpConfig::default()
        };
        let redirects = reqwest::redirect::Policy::none();
        let client = BlockingHttpClient::new(config, redirects, Duration::from_secs(7)).unwrap();
        assert_eq!(client.config().connect_timeout, Duration::from_secs(3));
        assert_eq!(client.timeout(), Duration::from_secs(7));

        let started = client.request(Method::GET, &url);
        let built = started.try_clone().unwrap().build().unwrap();
        assert_eq!(built.timeout(), Some(&Duration::from_secs(7)));
        let response = started.send().unwrap();
        assert_eq!(response.status(), StatusCode::FOUND);
        let head = request.recv().unwrap();
        assert_eq!(user_agent_of(&head), Some(USER_AGENT), "{head}");
    }
}

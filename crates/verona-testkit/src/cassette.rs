//! Record real provider traffic once and replay it in CI.
//!
//! Owned by #91: Provider record and replay.
//!
//! A *cassette* is a JSON file of recorded HTTP exchanges: each request
//! (method, path and query, headers, body) and its response (status, headers,
//! and the body as the chunks that arrived, so a streamed response replays as
//! a stream). The [`Redactor`] masks configured headers and query parameters.
//! It also checks for echoed values of at least eight bytes and explicitly
//! registered credentials across response chunks before saving them.
//!
//! Recording and replay both run a local HTTP server, and the adapter under
//! test points its base URL at [`CassetteSession::uri`]. The adapter therefore
//! sends through its own [`HttpClient`], the same transport it uses against
//! the real provider; nothing in the adapter knows a cassette is involved.
//!
//! - [`RecordingServer`] forwards every request to the real upstream, streams
//!   the response back unchanged, and keeps a redacted copy.
//! - [`ReplayServer`] answers from a [`Cassette`] and never opens an outbound
//!   connection. [`MatchMode::Strict`] requires the recorded requests, in
//!   order, with equal bodies; [`MatchMode::Loose`] matches on method and path
//!   in any order.
//! - [`CassetteSession`] picks between them from the environment: it replays
//!   unless [`RECORD_ENV`] is set, and it refuses to record when the `CI`
//!   variable says it runs in CI, so CI never records.
//!
//! # Example
//!
//! ```no_run
//! use verona_testkit::cassette::{CassetteConfig, CassetteSession};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Replays tests/cassettes/hello.json, or records it when run outside CI
//! // with VERONA_RECORD=1.
//! let session = CassetteSession::start(
//!     "tests/cassettes/hello.json",
//!     "https://api.anthropic.com",
//!     CassetteConfig::default(),
//! )
//! .await?;
//! let base_url = session.uri(); // Give this to the adapter as its base URL.
//! # let _ = base_url;
//! // ... run the adapter ...
//! session.finish()?; // Saves the recording, or checks the replay.
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use futures::StreamExt;
use futures::future::BoxFuture;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use verona_provider::http::{HttpClient, HttpConfig, HttpError};
use verona_types::secret::{REDACTED, Scrubber, Secret};

use crate::env;

/// The cassette format version this module reads and writes.
pub const CASSETTE_VERSION: u32 = 1;

/// The environment variable that switches [`CassetteSession`] to recording.
///
/// It is read with [`env::flag`]: any value other than empty, `0`, `false`,
/// `no` or `off` records.
pub const RECORD_ENV: &str = "VERONA_RECORD";

/// The environment variable CI systems set. It is read with [`env::flag`]:
/// when it is set to anything other than empty, `0`, `false`, `no` or `off`,
/// recording is refused.
pub const CI_ENV: &str = "CI";

/// A header the cassette servers add to responses they make up themselves,
/// rather than recorded or forwarded ones.
///
/// Its value is `unmatched` when replay found no recorded interaction for a
/// request, and `upstream-error` when recording could not reach the upstream.
pub const CASSETTE_HEADER: &str = "x-verona-cassette";

/// The [`CASSETTE_HEADER`] value on a `502` the recorder returns, and
/// records, when it could not get a response from the upstream.
pub const UPSTREAM_ERROR: &str = "upstream-error";

/// Request headers redacted by [`Redactor::default`].
pub const DEFAULT_REDACTED_HEADERS: [&str; 10] = [
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-goog-api-key",
    "ocp-apim-subscription-key",
    "x-amz-security-token",
    "cookie",
    "set-cookie",
    "x-session-token",
];

/// Query parameters redacted by [`Redactor::default`].
pub const DEFAULT_REDACTED_QUERY_PARAMS: [&str; 6] =
    ["key", "api_key", "api-key", "apikey", "access_token", "sig"];

/// Hop-by-hop and transport headers that are neither forwarded nor recorded.
const SKIPPED_REQUEST_HEADERS: [&str; 10] = [
    "host",
    "content-length",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "proxy-connection",
    "accept-encoding",
];

/// Response headers the replay server sets itself, so they are not recorded.
const SKIPPED_RESPONSE_HEADERS: [&str; 6] = [
    "content-length",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "trailer",
    "upgrade",
];

/// A set of recorded HTTP exchanges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cassette {
    /// The format version, [`CASSETTE_VERSION`] when written by this module.
    pub version: u32,
    /// The exchanges, in the order their requests arrived.
    pub interactions: Vec<Interaction>,
}

impl Default for Cassette {
    fn default() -> Self {
        Self::new()
    }
}

impl Cassette {
    /// An empty cassette.
    #[must_use]
    pub fn new() -> Self {
        Self {
            version: CASSETTE_VERSION,
            interactions: Vec::new(),
        }
    }

    /// Parses a cassette from JSON.
    ///
    /// # Errors
    ///
    /// [`CassetteError::Format`] for invalid JSON or a wrong shape, and
    /// [`CassetteError::Version`] for a version this module cannot read.
    pub fn from_json(json: &str) -> Result<Self, CassetteError> {
        let value: serde_json::Value = serde_json::from_str(json)?;
        let found = value
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if found != u64::from(CASSETTE_VERSION) {
            return Err(CassetteError::Version { found });
        }
        Ok(serde_json::from_value(value)?)
    }

    /// The cassette as pretty-printed JSON, ending in a newline.
    ///
    /// # Errors
    ///
    /// [`CassetteError::Format`] if serialization fails, which it does not
    /// for cassettes built by this module.
    pub fn to_json(&self) -> Result<String, CassetteError> {
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    /// Reads a cassette file.
    ///
    /// # Errors
    ///
    /// [`CassetteError::Missing`] if the file does not exist,
    /// [`CassetteError::Io`] if it cannot be read, and the errors of
    /// [`Cassette::from_json`].
    pub fn load(path: impl AsRef<Path>) -> Result<Self, CassetteError> {
        let path = path.as_ref();
        let json = std::fs::read_to_string(path).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                CassetteError::Missing {
                    path: path.to_owned(),
                }
            } else {
                CassetteError::Io {
                    path: path.to_owned(),
                    source,
                }
            }
        })?;
        Self::from_json(&json)
    }

    /// Writes the cassette to `path`, creating parent directories.
    ///
    /// # Errors
    ///
    /// [`CassetteError::Io`] if the file cannot be written.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), CassetteError> {
        let path = path.as_ref();
        let io_error = |source| CassetteError::Io {
            path: path.to_owned(),
            source,
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        std::fs::write(path, self.to_json()?).map_err(io_error)
    }
}

/// One recorded request and its response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interaction {
    /// The request, redacted.
    pub request: RecordedRequest,
    /// The response, redacted.
    pub response: RecordedResponse,
}

/// A recorded request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedRequest {
    /// The method, such as `POST`.
    pub method: String,
    /// The path and query, such as `/v1/messages?beta=true`.
    pub path: String,
    /// The headers as name and value pairs, names in lower case. Transport
    /// headers such as `host` and `content-length` are left out.
    pub headers: Vec<(String, String)>,
    /// The body.
    pub body: Body,
}

/// A recorded response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedResponse {
    /// The status code.
    pub status: u16,
    /// The headers as name and value pairs, names in lower case. Transport
    /// headers such as `content-length` are left out.
    pub headers: Vec<(String, String)>,
    /// One chunk per upstream chunk. A redaction spanning chunks puts
    /// its marker in the first one and can leave subsequent chunks empty.
    pub chunks: Vec<Body>,
    /// Set when the upstream body failed after these chunks. Replay then
    /// breaks the connection at the same point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RecordedResponse {
    /// The whole body: every chunk, joined.
    #[must_use]
    pub fn body(&self) -> Vec<u8> {
        self.chunks
            .iter()
            .flat_map(|chunk| chunk.as_bytes().iter().copied())
            .collect()
    }
}

/// A body or body chunk: text when it is valid UTF-8, bytes otherwise.
///
/// Text is stored as a JSON string; other bytes as `{"bytes": [...]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Body {
    /// UTF-8 text.
    Text(String),
    /// Bytes that are not valid UTF-8.
    Binary {
        /// The raw bytes.
        bytes: Vec<u8>,
    },
}

impl Default for Body {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl Body {
    /// A body holding `bytes`, as text when they are valid UTF-8.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(text) => Self::Text(text.to_owned()),
            Err(_) => Self::Binary {
                bytes: bytes.to_vec(),
            },
        }
    }

    /// The body's bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(text) => text.as_bytes(),
            Self::Binary { bytes } => bytes,
        }
    }

    /// Whether two bodies match: equal bytes, or both valid JSON and equal
    /// as JSON values, so key order and whitespace do not matter.
    #[must_use]
    pub fn matches(&self, other: &Self) -> bool {
        let (a, b) = (self.as_bytes(), other.as_bytes());
        if a == b {
            return true;
        }
        match (
            serde_json::from_slice::<serde_json::Value>(a),
            serde_json::from_slice::<serde_json::Value>(b),
        ) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
}

/// Decides what is removed from a recording.
///
/// Values of redacted headers and query parameters become [`REDACTED`].
/// Values and tokens after a scheme such as `Bearer` are also scrubbed
/// from the path, other headers and bodies of this exchange when they have
/// at least eight bytes. [`Redactor::secret`] also registers short credentials.
/// [`verona_types::secret::StreamScrubber`] matches literal and escaped
/// spellings even across response chunks.
///
/// Its `Debug` output names the redacted headers and query parameters but
/// shows only how many explicit secrets there are, never their values.
#[derive(Clone)]
pub struct Redactor {
    headers: BTreeSet<String>,
    query_params: BTreeSet<String>,
    secrets: Scrubber,
}

impl Default for Redactor {
    /// Redacts [`DEFAULT_REDACTED_HEADERS`] and
    /// [`DEFAULT_REDACTED_QUERY_PARAMS`].
    fn default() -> Self {
        Self {
            headers: DEFAULT_REDACTED_HEADERS
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            query_params: DEFAULT_REDACTED_QUERY_PARAMS
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            secrets: Scrubber::default(),
        }
    }
}

impl fmt::Debug for Redactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Redactor")
            .field("headers", &self.headers)
            .field("query_params", &self.query_params)
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

impl Redactor {
    /// The default redactor.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Also redacts the header `name` (case-insensitive).
    #[must_use]
    pub fn header(mut self, name: &str) -> Self {
        self.headers.insert(name.to_ascii_lowercase());
        self
    }

    /// Also redacts the query parameter `name` (case-insensitive).
    #[must_use]
    pub fn query_param(mut self, name: &str) -> Self {
        self.query_params.insert(name.to_ascii_lowercase());
        self
    }

    /// Also scrubs `value` wherever it appears. Blank values are ignored.
    #[must_use]
    pub fn secret(mut self, value: impl Into<String>) -> Self {
        self.secrets.add_credential(&Secret::new(value));
        self
    }

    /// Whether the header `name` is redacted.
    #[must_use]
    pub fn redacts_header(&self, name: &str) -> bool {
        self.headers.contains(&name.to_ascii_lowercase())
    }

    /// Whether the query parameter `name` is redacted.
    #[must_use]
    pub fn redacts_query_param(&self, name: &str) -> bool {
        self.query_params.contains(&name.to_ascii_lowercase())
    }

    /// Redacts a request, returning it with the scrubber to apply to the
    /// rest of the exchange.
    fn request(
        &self,
        method: &Method,
        path_and_query: &str,
        headers: &HeaderMap,
        body: &[u8],
    ) -> (RecordedRequest, Scrubber) {
        let mut scrubber = self.secrets.clone();
        for (name, value) in headers {
            if self.redacts_header(name.as_str()) {
                learn_secret(&mut scrubber, &String::from_utf8_lossy(value.as_bytes()));
            }
        }
        let path = self.redact_query(path_and_query, &mut scrubber);
        let request = RecordedRequest {
            method: method.as_str().to_owned(),
            path: scrubber.redact(&path).into_owned(),
            headers: self.headers(headers, &SKIPPED_REQUEST_HEADERS, &scrubber),
            body: Body::from_bytes(&scrubber.redact_bytes(body)),
        };
        (request, scrubber)
    }

    /// Redacts response headers and records the status.
    fn response(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        scrubber: &Scrubber,
    ) -> RecordedResponse {
        RecordedResponse {
            status: status.as_u16(),
            headers: self.headers(headers, &SKIPPED_RESPONSE_HEADERS, scrubber),
            chunks: Vec::new(),
            error: None,
        }
    }

    fn headers(
        &self,
        headers: &HeaderMap,
        skipped: &[&str],
        scrubber: &Scrubber,
    ) -> Vec<(String, String)> {
        headers
            .iter()
            .filter(|(name, _)| !skipped.contains(&name.as_str()))
            .map(|(name, value)| {
                let value = if self.redacts_header(name.as_str()) {
                    REDACTED.to_owned()
                } else {
                    scrubber
                        .redact(&String::from_utf8_lossy(value.as_bytes()))
                        .into_owned()
                };
                (name.as_str().to_owned(), value)
            })
            .collect()
    }

    fn redact_query(&self, path_and_query: &str, scrubber: &mut Scrubber) -> String {
        let Some((path, query)) = path_and_query.split_once('?') else {
            return path_and_query.to_owned();
        };
        let query: Vec<String> = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                // Names are compared decoded, so `%61pi_key` is `api_key`, and
                // both spellings of the value are scrubbed elsewhere.
                Some((key, value)) if self.redacts_query_param(&percent_decode(key)) => {
                    learn_secret(scrubber, value);
                    learn_secret(scrubber, &percent_decode(value));
                    format!("{key}={REDACTED}")
                }
                _ => pair.to_owned(),
            })
            .collect();
        format!("{path}?{}", query.join("&"))
    }
}

/// Decodes `%XX` escapes and `+` (a space in query strings), leaving
/// malformed escapes as they are.
fn percent_decode(input: &str) -> String {
    fn hex(digit: u8) -> Option<u8> {
        char::from(digit)
            .to_digit(16)
            .and_then(|value| u8::try_from(value).ok())
    }
    let bytes = input.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let escaped = match (byte, bytes.get(index + 1), bytes.get(index + 2)) {
            (b'%', Some(&high), Some(&low)) => hex(high).zip(hex(low)),
            _ => None,
        };
        if let Some((high, low)) = escaped {
            output.push((high << 4) | low);
            index += 3;
        } else {
            output.push(if byte == b'+' { b' ' } else { byte });
            index += 1;
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

/// Remembers a redacted value, and the token after its scheme, so they can
/// be scrubbed from the rest of the exchange.
fn learn_secret(scrubber: &mut Scrubber, value: &str) {
    let value = value.trim();
    scrubber.add(value);
    if let Some((_scheme, token)) = value.rsplit_once(' ') {
        scrubber.add(token);
    }
}

/// How replay matches incoming requests to recorded ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MatchMode {
    /// Requests must arrive in recorded order, each with the recorded method,
    /// path and query, and body (compared with [`Body::matches`]). Every
    /// recorded interaction must be played.
    #[default]
    Strict,
    /// A request plays the first unplayed interaction with the same method
    /// and path, ignoring the query, the body, and order. Interactions may go
    /// unplayed.
    Loose,
}

/// Options for recording and replay.
#[derive(Debug, Clone, Default)]
pub struct CassetteConfig {
    /// How replay matches requests.
    pub match_mode: MatchMode,
    /// What recording removes. Replay applies it to incoming requests too,
    /// so they compare equal to the redacted recording.
    pub redactor: Redactor,
}

/// Whether a [`CassetteSession`] records or replays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Answer from the cassette file. No request leaves the machine.
    Replay,
    /// Forward to the real upstream and write the cassette file.
    Record,
}

impl Mode {
    /// The mode the environment asks for: [`Mode::Record`] when
    /// [`RECORD_ENV`] is set, [`Mode::Replay`] otherwise.
    ///
    /// # Errors
    ///
    /// [`CassetteError::RecordingInCi`] when recording is asked for and
    /// [`CI_ENV`] is set.
    pub fn from_env() -> Result<Self, CassetteError> {
        Self::from_switches(env::flag(RECORD_ENV), env::flag(CI_ENV))
    }

    /// The mode for the given values of [`RECORD_ENV`] and [`CI_ENV`], `None`
    /// for a variable that is unset. Each is read as [`env::flag`] reads it.
    ///
    /// # Errors
    ///
    /// [`CassetteError::RecordingInCi`] when `record` and `ci` are both set.
    pub fn resolve(record: Option<&str>, ci: Option<&str>) -> Result<Self, CassetteError> {
        Self::from_switches(env::is_on(record), env::is_on(ci))
    }

    /// The mode for the given states of the two switches.
    fn from_switches(record: bool, ci: bool) -> Result<Self, CassetteError> {
        if !record {
            Ok(Self::Replay)
        } else if ci {
            Err(CassetteError::RecordingInCi)
        } else {
            Ok(Self::Record)
        }
    }
}

/// An error from loading, saving, recording or replaying a cassette.
#[derive(Debug, thiserror::Error)]
pub enum CassetteError {
    /// The cassette file could not be read or written.
    #[error("could not read or write cassette {}", .path.display())]
    Io {
        /// The cassette file.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// Replay was asked for, but the cassette file does not exist.
    #[error(
        "cassette {} does not exist; record it by running the test with {RECORD_ENV}=1 outside CI",
        .path.display()
    )]
    Missing {
        /// The cassette file.
        path: PathBuf,
    },
    /// The cassette is not valid JSON or has the wrong shape.
    #[error("invalid cassette")]
    Format(#[from] serde_json::Error),
    /// The cassette has a version this module cannot read.
    #[error("unsupported cassette version {found}; expected {CASSETTE_VERSION}")]
    Version {
        /// The version in the file, or 0 when it has none.
        found: u64,
    },
    /// Recording was asked for in CI, which never records.
    #[error("refusing to record a cassette in CI; unset {RECORD_ENV} or run outside CI")]
    RecordingInCi,
    /// The local server could not start.
    #[error("could not start the cassette server")]
    Server(#[source] io::Error),
    /// The client that forwards recorded requests could not be built.
    #[error("could not build the recording client")]
    Client(#[source] HttpError),
    /// Replay saw requests the cassette did not match, or, in strict mode,
    /// left recorded interactions unplayed.
    #[error("replay did not match the cassette:\n{}", .problems.join("\n"))]
    Replay {
        /// One line per problem.
        problems: Vec<String>,
    },
}

/// A response body that can stream and can fail part way.
type ResponseBody = UnsyncBoxBody<Bytes, BoxError>;
type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A request handler behind a local server.
trait Handler: Send + Sync + 'static {
    fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
    ) -> BoxFuture<'static, Response<ResponseBody>>;
}

/// A local HTTP/1.1 server on an ephemeral port, stopped on drop.
#[derive(Debug)]
struct LocalServer {
    uri: String,
    accept: JoinHandle<()>,
}

impl LocalServer {
    async fn start<H: Handler>(handler: Arc<H>) -> Result<Self, CassetteError> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(CassetteError::Server)?;
        let address = listener.local_addr().map_err(CassetteError::Server)?;
        #[expect(
            clippy::disallowed_methods,
            reason = "LocalServer holds the handle and aborts the task on drop"
        )]
        let accept = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    continue;
                };
                let handler = Arc::clone(&handler);
                #[expect(
                    clippy::disallowed_methods,
                    reason = "a connection ends with its client, which sees a failure itself"
                )]
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let handler = Arc::clone(&handler);
                        async move { Ok::<_, Infallible>(handler.handle(request).await) }
                    });
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "a connection that fails only affects its own client, which sees the error itself"
                    )]
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Ok(Self {
            uri: format!("http://{address}"),
            accept,
        })
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// A response the cassette server makes up, marked with [`CASSETTE_HEADER`].
fn own_response(
    status: StatusCode,
    marker: &'static str,
    message: String,
) -> Response<ResponseBody> {
    let mut response = Response::new(
        Full::new(Bytes::from(message))
            .map_err(|never: Infallible| match never {})
            .boxed_unsync(),
    );
    *response.status_mut() = status;
    response.headers_mut().insert(
        HeaderName::from_static(CASSETTE_HEADER),
        HeaderValue::from_static(marker),
    );
    response
}

/// Reads a whole request body.
async fn read_body(body: Incoming) -> Result<Bytes, hyper::Error> {
    Ok(body.collect().await?.to_bytes())
}

/// The request's path and query, or `/`.
fn path_and_query<B>(request: &Request<B>) -> String {
    request
        .uri()
        .path_and_query()
        .map_or_else(|| "/".to_owned(), ToString::to_string)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The guarded state stays consistent even if a holder panicked.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forwards requests to a real upstream and records them.
///
/// Requests go through the given [`HttpClient`]'s connection pool, with its
/// proxy and TLS settings. The client receives the upstream's response
/// unchanged and streamed as it arrives; only the recorded copy is redacted.
/// Interactions are kept in the order their requests arrived. When the
/// upstream cannot be reached, the client gets a `502` marked
/// [`UPSTREAM_ERROR`], and that `502` is recorded too, so replay fails the
/// same way.
///
/// This type records whenever it is started. Tests against a real provider
/// should go through [`CassetteSession`], which refuses to record in CI.
#[derive(Debug)]
pub struct RecordingServer {
    server: LocalServer,
    state: Arc<RecordState>,
}

#[derive(Debug)]
struct RecordState {
    upstream: String,
    client: HttpClient,
    redactor: Redactor,
    interactions: Mutex<Vec<Interaction>>,
}

impl RecordingServer {
    /// Starts recording exchanges with `upstream`, a base URL such as
    /// `https://api.anthropic.com`. A request for `/v1/messages` on this
    /// server goes to `<upstream>/v1/messages`.
    ///
    /// # Errors
    ///
    /// [`CassetteError::Server`] if the local server cannot start.
    pub async fn start(
        upstream: impl Into<String>,
        client: HttpClient,
        config: &CassetteConfig,
    ) -> Result<Self, CassetteError> {
        let state = Arc::new(RecordState {
            upstream: upstream.into().trim_end_matches('/').to_owned(),
            client,
            redactor: config.redactor.clone(),
            interactions: Mutex::new(Vec::new()),
        });
        let server = LocalServer::start(Arc::clone(&state)).await?;
        Ok(Self { server, state })
    }

    /// The base URL to point an adapter at, such as `http://127.0.0.1:4321`.
    #[must_use]
    pub fn uri(&self) -> &str {
        &self.server.uri
    }

    /// What has been recorded so far. During streaming, this includes only
    /// chunks already checked for secrets, including matches across chunks.
    #[must_use]
    pub fn cassette(&self) -> Cassette {
        Cassette {
            version: CASSETTE_VERSION,
            interactions: lock(&self.state.interactions).clone(),
        }
    }

    /// Stops the server and returns the recording. Read every response to
    /// its end first. EOF and upstream errors flush the checked bytes. If
    /// the client cancels early, the recording can omit unfinished chunks.
    #[must_use]
    pub fn finish(self) -> Cassette {
        self.cassette()
    }
}

impl Handler for RecordState {
    fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
    ) -> BoxFuture<'static, Response<ResponseBody>> {
        Box::pin(async move {
            match self.record(request).await {
                Ok(response) => response,
                Err(message) => own_response(StatusCode::BAD_GATEWAY, UPSTREAM_ERROR, message),
            }
        })
    }
}

impl RecordState {
    async fn record(
        self: Arc<Self>,
        request: Request<Incoming>,
    ) -> Result<Response<ResponseBody>, String> {
        let path = path_and_query(&request);
        let (parts, body) = request.into_parts();
        let body = read_body(body)
            .await
            .map_err(|error| format!("could not read the request body: {error}"))?;
        let (recorded_request, scrubber) =
            self.redactor
                .request(&parts.method, &path, &parts.headers, &body);
        // Take the next slot now, so the recording keeps the order requests
        // arrived in however long each upstream takes to answer.
        let index = {
            let mut interactions = lock(&self.interactions);
            interactions.push(Interaction {
                request: recorded_request,
                response: RecordedResponse {
                    status: StatusCode::BAD_GATEWAY.as_u16(),
                    headers: Vec::new(),
                    chunks: Vec::new(),
                    error: None,
                },
            });
            interactions.len() - 1
        };

        let upstream = match self.forward(&parts, &path, body).await {
            Ok(upstream) => upstream,
            Err(message) => {
                // Record the 502 the client saw, so replay fails the same
                // way and a retry that followed still lines up.
                let message = scrubber.redact(&message).into_owned();
                lock(&self.interactions)[index].response = RecordedResponse {
                    status: StatusCode::BAD_GATEWAY.as_u16(),
                    headers: vec![(CASSETTE_HEADER.to_owned(), UPSTREAM_ERROR.to_owned())],
                    chunks: vec![Body::Text(message.clone())],
                    error: None,
                };
                return Ok(own_response(
                    StatusCode::BAD_GATEWAY,
                    UPSTREAM_ERROR,
                    message,
                ));
            }
        };

        let status = upstream.status();
        let headers = upstream.headers().clone();
        lock(&self.interactions)[index].response =
            self.redactor.response(status, &headers, &scrubber);

        let mut response = Response::new(self.record_body(index, upstream, scrubber));
        *response.status_mut() = status;
        for (name, value) in &headers {
            if !SKIPPED_RESPONSE_HEADERS.contains(&name.as_str()) {
                response.headers_mut().append(name, value.clone());
            }
        }
        Ok(response)
    }

    // Keep undecided bytes in the forwarding stream, outside the snapshot.
    // A cancelled stream drops them without publishing them.
    fn record_body(
        self: Arc<Self>,
        index: usize,
        upstream: reqwest::Response,
        scrubber: Scrubber,
    ) -> ResponseBody {
        let state = Some((upstream, scrubber.into_stream()));
        let chunks = futures::stream::unfold(state, move |state| {
            let recorder = Arc::clone(&self);
            async move {
                let (mut upstream, mut stream) = state?;
                let next = upstream.chunk().await;
                let mut interactions = lock(&recorder.interactions);
                let response = &mut interactions[index].response;
                let save = |bytes: &[u8]| response.chunks.push(Body::from_bytes(bytes));
                match next {
                    Ok(Some(chunk)) => {
                        stream.push(&chunk, save);
                        Some((Ok(Frame::data(chunk)), Some((upstream, stream))))
                    }
                    end => {
                        let scrubber = stream.finish(save);
                        let error = end.err()?;
                        response.error = Some(scrubber.redact(&error.to_string()).into_owned());
                        Some((Err(BoxError::from(error)), None))
                    }
                }
            }
        });

        StreamBody::new(chunks).boxed_unsync()
    }
}

impl RecordState {
    /// Sends the request on to the upstream and waits for its headers.
    async fn forward(
        &self,
        parts: &http::request::Parts,
        path: &str,
        body: Bytes,
    ) -> Result<reqwest::Response, String> {
        let mut forward = self
            .client
            .request(parts.method.clone(), format!("{}{path}", self.upstream));
        for (name, value) in &parts.headers {
            if !SKIPPED_REQUEST_HEADERS.contains(&name.as_str())
                && name.as_str() != "proxy-authorization"
            {
                forward = forward.header(name, value);
            }
        }
        let forward = forward
            .body(body)
            .build()
            .map_err(|error| format!("could not build the upstream request: {error}"))?;
        self.client
            .reqwest()
            .execute(forward)
            .await
            .map_err(|error| format!("could not reach the upstream: {error}"))
    }
}

/// Answers requests from a [`Cassette`], without any outbound connection.
///
/// A request with no matching interaction gets a `404` marked with
/// [`CASSETTE_HEADER`] (non-retryable, so retry loops stop at once) and is
/// reported by [`ReplayServer::finish`].
#[derive(Debug)]
pub struct ReplayServer {
    server: LocalServer,
    state: Arc<ReplayState>,
}

#[derive(Debug)]
struct ReplayState {
    cassette: Cassette,
    match_mode: MatchMode,
    redactor: Redactor,
    progress: Mutex<ReplayProgress>,
}

#[derive(Debug, Default)]
struct ReplayProgress {
    played: Vec<bool>,
    next: usize,
    unmatched: Vec<String>,
}

impl ReplayServer {
    /// Starts replaying `cassette`.
    ///
    /// # Errors
    ///
    /// [`CassetteError::Server`] if the local server cannot start.
    pub async fn start(cassette: Cassette, config: &CassetteConfig) -> Result<Self, CassetteError> {
        let progress = ReplayProgress {
            played: vec![false; cassette.interactions.len()],
            ..ReplayProgress::default()
        };
        let state = Arc::new(ReplayState {
            cassette,
            match_mode: config.match_mode,
            redactor: config.redactor.clone(),
            progress: Mutex::new(progress),
        });
        let server = LocalServer::start(Arc::clone(&state)).await?;
        Ok(Self { server, state })
    }

    /// The base URL to point an adapter at, such as `http://127.0.0.1:4321`.
    #[must_use]
    pub fn uri(&self) -> &str {
        &self.server.uri
    }

    /// How many recorded interactions have been played.
    #[must_use]
    pub fn played(&self) -> usize {
        lock(&self.state.progress)
            .played
            .iter()
            .filter(|played| **played)
            .count()
    }

    /// Stops the server and checks the replay.
    ///
    /// # Errors
    ///
    /// [`CassetteError::Replay`] if any request went unmatched, or, in
    /// [`MatchMode::Strict`], any recorded interaction went unplayed.
    pub fn finish(self) -> Result<(), CassetteError> {
        let progress = lock(&self.state.progress);
        let mut problems = progress.unmatched.clone();
        if self.state.match_mode == MatchMode::Strict {
            for (index, played) in progress.played.iter().enumerate() {
                if !played {
                    let request = &self.state.cassette.interactions[index].request;
                    problems.push(format!(
                        "interaction {index} ({} {}) was never requested",
                        request.method, request.path
                    ));
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(CassetteError::Replay { problems })
        }
    }
}

impl Handler for ReplayState {
    fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
    ) -> BoxFuture<'static, Response<ResponseBody>> {
        Box::pin(async move {
            let path = path_and_query(&request);
            let (parts, body) = request.into_parts();
            let body = match read_body(body).await {
                Ok(body) => body,
                Err(error) => {
                    return own_response(
                        StatusCode::BAD_REQUEST,
                        "unmatched",
                        format!("could not read the request body: {error}"),
                    );
                }
            };
            let (incoming, _) = self
                .redactor
                .request(&parts.method, &path, &parts.headers, &body);
            match self.find(&incoming) {
                Ok(index) => replay_response(&self.cassette.interactions[index].response),
                Err(problem) => own_response(StatusCode::NOT_FOUND, "unmatched", problem),
            }
        })
    }
}

impl ReplayState {
    /// Claims the interaction that answers `incoming`, or describes why none
    /// does (and remembers that for [`ReplayServer::finish`]).
    fn find(&self, incoming: &RecordedRequest) -> Result<usize, String> {
        let interactions = &self.cassette.interactions;
        let mut progress = lock(&self.progress);
        let found = match self.match_mode {
            MatchMode::Strict => {
                let index = progress.next;
                match interactions.get(index) {
                    Some(recorded) => strict_difference(&recorded.request, incoming)
                        .map(|difference| {
                            format!(
                                "{} {}: expected interaction {index} ({} {}), but the {difference} differs",
                                incoming.method,
                                incoming.path,
                                recorded.request.method,
                                recorded.request.path
                            )
                        })
                        .map_or(Ok(index), Err),
                    None => Err(format!(
                        "{} {}: every recorded interaction has been played",
                        incoming.method, incoming.path
                    )),
                }
            }
            MatchMode::Loose => interactions
                .iter()
                .enumerate()
                .position(|(index, recorded)| {
                    !progress.played[index]
                        && recorded.request.method == incoming.method
                        && path_only(&recorded.request.path) == path_only(&incoming.path)
                })
                .ok_or_else(|| {
                    format!(
                        "{} {}: no unplayed interaction with this method and path",
                        incoming.method, incoming.path
                    )
                }),
        };
        match found {
            Ok(index) => {
                progress.played[index] = true;
                progress.next = index + 1;
                Ok(index)
            }
            Err(problem) => {
                progress.unmatched.push(problem.clone());
                Err(problem)
            }
        }
    }
}

/// What differs between a recorded request and an incoming one under
/// [`MatchMode::Strict`], if anything.
fn strict_difference(
    recorded: &RecordedRequest,
    incoming: &RecordedRequest,
) -> Option<&'static str> {
    if recorded.method != incoming.method {
        Some("method")
    } else if recorded.path != incoming.path {
        Some("path")
    } else if !recorded.body.matches(&incoming.body) {
        Some("body")
    } else {
        None
    }
}

/// A path without its query.
fn path_only(path: &str) -> &str {
    path.split_once('?').map_or(path, |(path, _)| path)
}

/// The recorded response, streamed chunk by chunk.
fn replay_response(recorded: &RecordedResponse) -> Response<ResponseBody> {
    let chunks: Vec<Result<Frame<Bytes>, BoxError>> = recorded
        .chunks
        .iter()
        .map(|chunk| Ok(Frame::data(Bytes::copy_from_slice(chunk.as_bytes()))))
        .chain(
            recorded
                .error
                .iter()
                .map(|error| Err(BoxError::from(format!("recorded stream error: {error}")))),
        )
        .collect();
    // Yielding before each frame lets the server flush the previous one, so
    // chunks go out separately and a recorded error arrives after the data
    // that preceded it, as it did from the upstream.
    let frames = futures::stream::iter(chunks).then(|frame| async move {
        tokio::task::yield_now().await;
        frame
    });
    let mut response = Response::new(StreamBody::new(frames).boxed_unsync());
    *response.status_mut() =
        StatusCode::from_u16(recorded.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    for (name, value) in &recorded.headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            response.headers_mut().append(name, value);
        }
    }
    response
}

/// A cassette-backed test session: replays by default, records on request.
///
/// See [`Mode::from_env`] for how the mode is chosen. Point the adapter's
/// base URL at [`CassetteSession::uri`] and call [`CassetteSession::finish`]
/// when the test is done.
#[derive(Debug)]
pub enum CassetteSession {
    /// Replaying a cassette file.
    Replay(ReplayServer),
    /// Recording to a cassette file.
    Record {
        /// The recording server.
        server: RecordingServer,
        /// Where [`CassetteSession::finish`] writes the cassette.
        path: PathBuf,
    },
}

impl CassetteSession {
    /// Starts a session in the mode the environment asks for.
    ///
    /// # Errors
    ///
    /// The errors of [`Mode::from_env`] and
    /// [`CassetteSession::start_with_mode`].
    pub async fn start(
        path: impl AsRef<Path>,
        upstream: impl Into<String>,
        config: CassetteConfig,
    ) -> Result<Self, CassetteError> {
        Self::start_with_mode(Mode::from_env()?, path, upstream, config).await
    }

    /// Starts a session in `mode`. Replay reads the cassette at `path`;
    /// recording forwards to `upstream` with a default [`HttpClient`].
    ///
    /// # Errors
    ///
    /// [`CassetteError::RecordingInCi`] when recording while [`CI_ENV`] is
    /// set, the errors of [`Cassette::load`] when replaying, and
    /// [`CassetteError::Server`] or [`CassetteError::Client`] if the server
    /// or client cannot start.
    pub async fn start_with_mode(
        mode: Mode,
        path: impl AsRef<Path>,
        upstream: impl Into<String>,
        config: CassetteConfig,
    ) -> Result<Self, CassetteError> {
        let path = path.as_ref();
        match mode {
            Mode::Replay => {
                let cassette = Cassette::load(path)?;
                Ok(Self::Replay(ReplayServer::start(cassette, &config).await?))
            }
            Mode::Record => {
                if env::flag(CI_ENV) {
                    return Err(CassetteError::RecordingInCi);
                }
                let client =
                    HttpClient::new(HttpConfig::default()).map_err(CassetteError::Client)?;
                let server = RecordingServer::start(upstream, client, &config).await?;
                Ok(Self::Record {
                    server,
                    path: path.to_owned(),
                })
            }
        }
    }

    /// Whether this session records or replays.
    #[must_use]
    pub fn mode(&self) -> Mode {
        match self {
            Self::Replay(_) => Mode::Replay,
            Self::Record { .. } => Mode::Record,
        }
    }

    /// The base URL to point the adapter at.
    #[must_use]
    pub fn uri(&self) -> &str {
        match self {
            Self::Replay(server) => server.uri(),
            Self::Record { server, .. } => server.uri(),
        }
    }

    /// Ends the session: saves the recording, or checks the replay.
    ///
    /// # Errors
    ///
    /// [`CassetteError::Io`] if the recording cannot be saved, and
    /// [`CassetteError::Replay`] if the replay did not match.
    pub fn finish(self) -> Result<(), CassetteError> {
        match self {
            Self::Replay(server) => server.finish(),
            Self::Record { server, path } => server.finish().save(path),
        }
    }
}

#[cfg(test)]
mod tests {
    use verona_provider::http::{HttpResponse, ProxyConfig};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    /// More than any response these tests read.
    const BODY_LIMIT: usize = 64 * 1024;

    const SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\"}\n\n\
                       event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    /// A client that talks to the local servers directly, whatever proxy the
    /// environment configures.
    fn client() -> HttpClient {
        HttpClient::new(HttpConfig {
            proxy: ProxyConfig::Disabled,
            ..HttpConfig::default()
        })
        .expect("client builds")
    }

    async fn post(
        client: &HttpClient,
        url: String,
        headers: &[(&str, &str)],
        body: &str,
    ) -> Result<HttpResponse, HttpError> {
        let mut request = client.post(url).body(body.to_owned());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        client.send(request).await
    }

    fn interaction(method: &str, path: &str, body: &str, response: &str) -> Interaction {
        Interaction {
            request: RecordedRequest {
                method: method.to_owned(),
                path: path.to_owned(),
                headers: Vec::new(),
                body: Body::Text(body.to_owned()),
            },
            response: RecordedResponse {
                status: 200,
                headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
                chunks: vec![Body::Text(response.to_owned())],
                error: None,
            },
        }
    }

    fn cassette(interactions: Vec<Interaction>) -> Cassette {
        Cassette {
            version: CASSETTE_VERSION,
            interactions,
        }
    }

    fn config(match_mode: MatchMode) -> CassetteConfig {
        CassetteConfig {
            match_mode,
            ..CassetteConfig::default()
        }
    }

    #[tokio::test]
    async fn record_then_replay_round_trip() {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "sk-ant-recording-key-0001"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("request-id", "req_123")
                    .set_body_raw(SSE, "text/event-stream"),
            )
            .expect(1)
            .mount(&upstream)
            .await;

        let request_body = r#"{"model":"m","stream":true}"#;
        let recorder = RecordingServer::start(upstream.uri(), client(), &CassetteConfig::default())
            .await
            .expect("recorder starts");
        let response = post(
            &client(),
            format!("{}/v1/messages", recorder.uri()),
            &[
                ("x-api-key", "sk-ant-recording-key-0001"),
                ("anthropic-version", "2023-06-01"),
            ],
            request_body,
        )
        .await
        .expect("tape request succeeds");
        assert_eq!(response.request_id(), Some(&"req_123".into()));
        assert_eq!(response.text_limited(BODY_LIMIT).await.expect("body"), SSE);
        let tape = recorder.finish();

        // The upstream saw exactly one request; replay must not reach it.
        upstream.verify().await;
        drop(upstream);

        assert_eq!(tape.interactions.len(), 1);
        let only = &tape.interactions[0];
        assert_eq!(only.request.method, "POST");
        assert_eq!(only.request.path, "/v1/messages");
        assert!(
            only.request
                .body
                .matches(&Body::Text(request_body.to_owned()))
        );
        assert!(
            only.request
                .headers
                .contains(&("anthropic-version".to_owned(), "2023-06-01".to_owned()))
        );
        assert_eq!(only.response.status, 200);
        assert_eq!(only.response.body(), SSE.as_bytes());

        // Through the file format and back.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("round-trip/cassette.json");
        tape.save(&path).expect("saves");
        let loaded = Cassette::load(&path).expect("loads");
        assert_eq!(loaded, tape);

        let session = CassetteSession::start_with_mode(
            Mode::Replay,
            &path,
            "http://unused.invalid",
            CassetteConfig::default(),
        )
        .await
        .expect("replay starts");
        assert_eq!(session.mode(), Mode::Replay);
        // A different key replays the same exchange: keys are never compared.
        let response = post(
            &client(),
            format!("{}/v1/messages", session.uri()),
            &[("x-api-key", "sk-ant-some-other-key-0002")],
            // Key order and whitespace do not matter for JSON bodies.
            r#"{ "stream": true, "model": "m" }"#,
        )
        .await
        .expect("replayed request succeeds");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.request_id(), Some(&"req_123".into()));
        assert_eq!(
            response
                .headers()
                .get("content-type")
                .map(HeaderValue::as_bytes),
            Some(&b"text/event-stream"[..])
        );
        assert_eq!(response.text_limited(BODY_LIMIT).await.expect("body"), SSE);
        session.finish().expect("every interaction played");
    }

    #[tokio::test]
    async fn recorder_forwards_split_credentials_but_never_replays_them() {
        let mut source = interaction("POST", "/stream", "", "before fixture-");
        source
            .response
            .chunks
            .extend([Body::from_bytes(b"split-"), Body::from_bytes(b"key after")]);
        let upstream = ReplayServer::start(cassette(vec![source]), &CassetteConfig::default())
            .await
            .expect("mock upstream");
        let recorder = RecordingServer::start(upstream.uri(), client(), &CassetteConfig::default())
            .await
            .expect("recorder");
        let response = post(
            &client(),
            format!("{}/stream", recorder.uri()),
            &[("x-api-key", "fixture-split-key")],
            "",
        )
        .await
        .expect("request");
        assert_eq!(
            response.bytes_limited(BODY_LIMIT).await.expect("live body"),
            "before fixture-split-key after"
        );
        upstream.finish().expect("upstream finished");
        let tape = recorder.finish();
        assert_eq!(
            tape.interactions[0].response.body(),
            b"before [REDACTED] after"
        );
        let replay = ReplayServer::start(tape, &CassetteConfig::default())
            .await
            .expect("start replay");
        let response = post(&client(), format!("{}/stream", replay.uri()), &[], "")
            .await
            .expect("replay request");
        assert_eq!(
            response
                .bytes_limited(BODY_LIMIT)
                .await
                .expect("replayed body"),
            "before [REDACTED] after"
        );
        replay.finish().expect("replayed");
    }

    #[tokio::test]
    async fn unfinished_recordings_hide_pending_bytes_and_failures_flush_only_clean_chunks() {
        for cancel in [true, false] {
            let recorder = RecordingServer::start(
                "http://unused.invalid",
                client(),
                &CassetteConfig::default(),
            )
            .await
            .unwrap();
            let mut entry = interaction("POST", "/", "", "");
            entry.response.chunks.clear();
            lock(&recorder.state.interactions).push(entry);
            let mut scrubber = Scrubber::default();
            scrubber.add("fixture-split-key");
            let chunks = futures::stream::iter([
                Ok(Bytes::from_static(b"fixture-")),
                Ok(Bytes::from_static(b"split-key\xff after!")),
                Err(io::Error::other("fixture-split-key")),
            ]);
            let upstream = Response::new(reqwest::Body::wrap_stream(chunks));
            let mut live = Arc::clone(&recorder.state).record_body(0, upstream.into(), scrubber);
            let first = live.frame().await.unwrap().unwrap().into_data().unwrap();
            assert_eq!(first, "fixture-");
            assert!(!format!("{recorder:?}").contains("fixture-"));
            assert_eq!(recorder.cassette().interactions[0].response.chunks.len(), 0);
            if cancel {
                drop(live);
                assert_eq!(recorder.finish().interactions[0].response.chunks.len(), 0);
                continue;
            }
            let second = live.frame().await.unwrap().unwrap().into_data().unwrap();
            assert_eq!(second.as_ref(), b"split-key\xff after!");
            // The first chunk is safe to publish before the stream ends.
            let snapshot = recorder.cassette();
            assert_eq!(
                snapshot.interactions[0].response.body(),
                REDACTED.as_bytes()
            );
            assert!(!snapshot.to_json().unwrap().contains("fixture-"));
            assert!(live.frame().await.unwrap().is_err());
            let tape = recorder.finish();
            let saved = &tape.interactions[0].response;
            assert_eq!(saved.body(), b"[REDACTED]\xff after!");
            assert!(saved.error.is_some());
            assert!(!tape.to_json().unwrap().contains("fixture-"));
        }
    }

    #[tokio::test]
    async fn recording_redacts_keys_and_echoed_secrets() {
        let api_key = "sk-ant-api03-super-secret-value";
        let bearer = "oauth-token-also-very-secret";
        let query_key = "AIzaQueryParamSecretValue";
        let body_secret = "explicit-body-secret";

        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("set-cookie", "session=cookie-secret-value")
                    .insert_header("x-echo", format!("got {api_key}"))
                    .set_body_string(format!(
                        "{{\"error\":\"invalid x-api-key {api_key} or bearer {bearer}\"}}"
                    )),
            )
            .mount(&upstream)
            .await;

        let config = CassetteConfig {
            redactor: Redactor::new().secret(body_secret),
            ..CassetteConfig::default()
        };
        let recorder = RecordingServer::start(upstream.uri(), client(), &config)
            .await
            .expect("recorder starts");
        let error = post(
            &client(),
            format!(
                "{}/v1/models/m:generate?alt=sse&key={query_key}",
                recorder.uri()
            ),
            &[
                ("x-api-key", api_key),
                ("authorization", &format!("Bearer {bearer}")),
            ],
            &format!("{{\"note\":\"{body_secret}\"}}"),
        )
        .await
        .expect_err("upstream answered 401");
        // The client still sees the real response; only the recording is
        // redacted.
        assert_eq!(error.status(), Some(StatusCode::UNAUTHORIZED));
        let tape = recorder.finish();
        let json = tape.to_json().expect("serializes");

        for secret in [
            api_key,
            bearer,
            query_key,
            body_secret,
            "cookie-secret-value",
        ] {
            assert!(!json.contains(secret), "{secret} leaked into:\n{json}");
        }
        let only = &tape.interactions[0];
        assert_eq!(
            only.request.path,
            format!("/v1/models/m:generate?alt=sse&key={REDACTED}")
        );
        let request_header = |name: &str| {
            only.request
                .headers
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(request_header("x-api-key"), Some(REDACTED));
        assert_eq!(request_header("authorization"), Some(REDACTED));
        assert_eq!(
            only.request.body,
            Body::Text(format!("{{\"note\":\"{REDACTED}\"}}"))
        );
        assert!(
            only.response
                .headers
                .contains(&("x-echo".to_owned(), format!("got {REDACTED}")))
        );
        assert!(
            only.response
                .headers
                .contains(&("set-cookie".to_owned(), REDACTED.to_owned()))
        );
        assert_eq!(only.response.status, 401);
    }

    #[tokio::test]
    async fn strict_replay_rejects_a_different_body() {
        let server = ReplayServer::start(
            cassette(vec![interaction(
                "POST",
                "/v1/messages",
                r#"{"a":1}"#,
                "ok",
            )]),
            &config(MatchMode::Strict),
        )
        .await
        .expect("starts");
        let error = post(
            &client(),
            format!("{}/v1/messages", server.uri()),
            &[],
            r#"{"a":2}"#,
        )
        .await
        .expect_err("unmatched");
        let HttpError::Status(status) = error else {
            panic!("expected a status error, got {error:?}");
        };
        assert_eq!(status.status, StatusCode::NOT_FOUND);
        assert_eq!(
            status
                .headers
                .get(CASSETTE_HEADER)
                .map(HeaderValue::as_bytes),
            Some(&b"unmatched"[..])
        );
        assert!(status.body.contains("body differs"), "{}", status.body);
        let CassetteError::Replay { problems } = server.finish().expect_err("mismatch reported")
        else {
            panic!("expected a replay error");
        };
        // The unmatched request, and the interaction it left unplayed.
        assert_eq!(problems.len(), 2, "{problems:?}");
    }

    #[tokio::test]
    async fn strict_replay_requires_recorded_order() {
        let server = ReplayServer::start(
            cassette(vec![
                interaction("POST", "/first", "", "one"),
                interaction("POST", "/second", "", "two"),
            ]),
            &config(MatchMode::Strict),
        )
        .await
        .expect("starts");
        let client = client();
        post(&client, format!("{}/second", server.uri()), &[], "")
            .await
            .expect_err("out of order");
        for (path, expected) in [("/first", "one"), ("/second", "two")] {
            let response = post(&client, format!("{}{path}", server.uri()), &[], "")
                .await
                .expect("in order");
            assert_eq!(
                response.text_limited(BODY_LIMIT).await.expect("body"),
                expected
            );
        }
        assert_eq!(server.played(), 2);
        assert!(
            server.finish().is_err(),
            "the out-of-order request is reported"
        );
    }

    #[tokio::test]
    async fn strict_replay_reports_unplayed_interactions() {
        let server = ReplayServer::start(
            cassette(vec![interaction("POST", "/only", "", "one")]),
            &config(MatchMode::Strict),
        )
        .await
        .expect("starts");
        let CassetteError::Replay { problems } = server.finish().expect_err("unplayed") else {
            panic!("expected a replay error");
        };
        assert_eq!(problems, ["interaction 0 (POST /only) was never requested"]);
    }

    #[tokio::test]
    async fn loose_replay_ignores_order_body_and_query() {
        let server = ReplayServer::start(
            cassette(vec![
                interaction("POST", "/first?x=1", r#"{"a":1}"#, "one"),
                interaction("POST", "/second", "", "two"),
                interaction("POST", "/unused", "", "three"),
            ]),
            &config(MatchMode::Loose),
        )
        .await
        .expect("starts");
        let client = client();
        for (path, expected) in [("/second", "two"), ("/first?x=2", "one")] {
            let response = post(&client, format!("{}{path}", server.uri()), &[], "different")
                .await
                .expect("matches loosely");
            assert_eq!(
                response.text_limited(BODY_LIMIT).await.expect("body"),
                expected
            );
        }
        // Each interaction plays once.
        post(&client, format!("{}/second", server.uri()), &[], "")
            .await
            .expect_err("already played");
        let CassetteError::Replay { problems } = server.finish().expect_err("one unmatched") else {
            panic!("expected a replay error");
        };
        // The unused interaction is not a problem in loose mode.
        assert_eq!(problems.len(), 1, "{problems:?}");
    }

    #[tokio::test]
    async fn replay_streams_chunks_and_recorded_errors() {
        let mut streamed = interaction("POST", "/stream", "", "data: 1\n\n");
        streamed
            .response
            .chunks
            .push(Body::Text("data: 2\n\n".to_owned()));
        streamed.response.chunks.push(Body::Binary {
            bytes: vec![0xff, 0xfe],
        });
        let mut broken = interaction("POST", "/broken", "", "data: partial\n\n");
        broken.response.error = Some("connection reset".to_owned());
        let server =
            ReplayServer::start(cassette(vec![streamed, broken]), &config(MatchMode::Strict))
                .await
                .expect("starts");
        let client = client();

        let response = post(&client, format!("{}/stream", server.uri()), &[], "")
            .await
            .expect("replays");
        let body = response
            .bytes_limited(BODY_LIMIT)
            .await
            .expect("whole body");
        assert_eq!(&body[..], b"data: 1\n\ndata: 2\n\n\xff\xfe");

        let response = post(&client, format!("{}/broken", server.uri()), &[], "")
            .await
            .expect("headers arrive");
        let mut stream = response.into_byte_stream();
        let mut received = Vec::new();
        let mut failed = false;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => received.extend_from_slice(&chunk),
                Err(_) => failed = true,
            }
        }
        assert!(failed, "the tape error breaks the stream");
        assert_eq!(received, b"data: partial\n\n");
        server.finish().expect("both played");
    }

    #[tokio::test]
    async fn replaying_a_missing_cassette_says_how_to_record() {
        let dir = tempfile::tempdir().expect("temp dir");
        let error = CassetteSession::start_with_mode(
            Mode::Replay,
            dir.path().join("does-not-exist.json"),
            "http://unused.invalid",
            CassetteConfig::default(),
        )
        .await
        .expect_err("missing");
        assert!(matches!(error, CassetteError::Missing { .. }));
        assert!(error.to_string().contains(RECORD_ENV));
    }

    #[test]
    fn mode_from_flags_never_records_in_ci() {
        assert_eq!(Mode::resolve(None, None).expect("ok"), Mode::Replay);
        assert_eq!(Mode::resolve(Some("0"), None).expect("ok"), Mode::Replay);
        assert_eq!(
            Mode::resolve(Some(""), Some("true")).expect("ok"),
            Mode::Replay
        );
        assert_eq!(Mode::resolve(Some("1"), None).expect("ok"), Mode::Record);
        assert_eq!(
            Mode::resolve(Some("1"), Some("false")).expect("ok"),
            Mode::Record
        );
        for ci in ["true", "1", "yes"] {
            assert!(matches!(
                Mode::resolve(Some("1"), Some(ci)),
                Err(CassetteError::RecordingInCi)
            ));
        }
    }

    #[test]
    fn cassette_version_is_checked() {
        let json = cassette(vec![interaction("GET", "/", "", "ok")])
            .to_json()
            .expect("serializes");
        assert!(Cassette::from_json(&json).is_ok());
        let future = json.replacen("\"version\": 1", "\"version\": 2", 1);
        assert!(matches!(
            Cassette::from_json(&future),
            Err(CassetteError::Version { found: 2 })
        ));
    }

    #[test]
    fn bodies_store_text_and_bytes() {
        let text = Body::from_bytes(b"hello");
        assert_eq!(serde_json::to_string(&text).expect("ok"), "\"hello\"");
        let binary = Body::from_bytes(&[0xff]);
        let json = serde_json::to_string(&binary).expect("ok");
        assert_eq!(json, r#"{"bytes":[255]}"#);
        assert_eq!(serde_json::from_str::<Body>(&json).expect("ok"), binary);
    }

    #[test]
    fn cassette_scrubs_escaped_credentials_without_changing_other_bytes_or_markers() {
        let redactor = Redactor::new()
            .secret("  ")
            .secret("RE")
            .secret("key\u{1}end");
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer tok\"1234"),
        );
        let (request, _) = redactor.request(
            &Method::POST,
            "/?key=token-1234",
            &headers,
            b"\xffkey\\u0001end  key\\u{1}end  RE token-1234 tok\\\"1234\xfe",
        );
        assert_eq!(
            request.body.as_bytes(),
            b"\xff[REDACTED]  [REDACTED]  [REDACTED] [REDACTED] [REDACTED]\xfe",
        );
        assert_eq!(request.path, "/?key=[REDACTED]");
        // Credentials learned from one request stay local to its exchange.
        let body = b"token-1234 tok\\\"1234";
        let (next, _) = redactor.request(&Method::POST, "/", &HeaderMap::new(), body);
        assert_eq!(next.body.as_bytes(), body);
    }

    #[test]
    fn short_redacted_values_are_not_scrubbed_elsewhere() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", HeaderValue::from_static("abc"));
        let (request, _) = Redactor::new().request(&Method::POST, "/", &headers, b"abc abc");
        assert_eq!(
            request.headers,
            [("x-api-key".to_owned(), REDACTED.to_owned())]
        );
        assert_eq!(request.body, Body::Text("abc abc".to_owned()));
    }

    #[test]
    fn encoded_query_params_are_recognised_and_scrubbed() {
        let (request, _) = Redactor::new().request(
            &Method::POST,
            "/v1/x?alt=sse&%61pi_key=secret%2Fvalue-12345",
            &HeaderMap::new(),
            b"{\"error\":\"bad key secret/value-12345\"}",
        );
        assert_eq!(request.path, format!("/v1/x?alt=sse&%61pi_key={REDACTED}"));
        assert_eq!(
            request.body,
            Body::Text(format!("{{\"error\":\"bad key {REDACTED}\"}}"))
        );
    }

    #[test]
    fn debug_output_counts_secrets_without_showing_them() {
        const SECRET: &str = "sk-test-0123456789abcdef";
        let redactor = Redactor::new().header("X-Custom-Auth").secret(SECRET);
        let config = CassetteConfig {
            redactor: redactor.clone(),
            ..CassetteConfig::default()
        };
        for debug in [
            format!("{redactor:?}"),
            format!("{redactor:#?}"),
            format!("{config:?}"),
            format!("{config:#?}"),
        ] {
            assert!(!debug.contains(SECRET), "secret in {debug}");
            assert!(debug.contains("secrets: 1"), "no count in {debug}");
            assert!(debug.contains("\"x-custom-auth\""), "no header in {debug}");
            assert!(debug.contains("\"api_key\""), "no query param in {debug}");
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer learned-token-0123456789"),
        );
        let (_, scrubber) = redactor.request(&Method::POST, "/", &headers, b"");
        // The explicit secret, the header value and the token after `Bearer`.
        assert_eq!(format!("{scrubber:?}"), "Scrubber { secrets: 3 }");
    }

    #[test]
    fn percent_decode_handles_edges() {
        assert_eq!(percent_decode("a%2Fb+c"), "a/b c");
        assert_eq!(percent_decode("%61pi_key"), "api_key");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits the slow request"
    )]
    async fn recording_keeps_request_arrival_order() {
        let upstream = MockServer::start().await;
        Mock::given(path("/slow"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("slow")
                    .set_delay(std::time::Duration::from_millis(300)),
            )
            .mount(&upstream)
            .await;
        Mock::given(path("/fast"))
            .respond_with(ResponseTemplate::new(200).set_body_string("fast"))
            .mount(&upstream)
            .await;
        let recorder = RecordingServer::start(upstream.uri(), client(), &CassetteConfig::default())
            .await
            .expect("recorder starts");
        let client = client();

        let slow = tokio::spawn({
            let client = client.clone();
            let url = format!("{}/slow", recorder.uri());
            async move {
                post(&client, url, &[], "")
                    .await?
                    .text_limited(BODY_LIMIT)
                    .await
            }
        });
        // Send the fast request only once the slow one has arrived.
        while recorder.cassette().interactions.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let fast = post(&client, format!("{}/fast", recorder.uri()), &[], "")
            .await
            .expect("fast")
            .text_limited(BODY_LIMIT)
            .await
            .expect("fast body");
        assert_eq!(fast, "fast");
        let slow = slow.await.expect("joins").expect("slow");
        assert_eq!(slow, "slow");

        let tape = recorder.finish();
        let paths: Vec<&str> = tape
            .interactions
            .iter()
            .map(|interaction| interaction.request.path.as_str())
            .collect();
        assert_eq!(paths, ["/slow", "/fast"]);
        assert_eq!(tape.interactions[0].response.body(), b"slow");
    }

    #[tokio::test]
    async fn upstream_failures_are_recorded_and_replayed() {
        // A port nothing listens on.
        let closed = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("binds")
            .local_addr()
            .expect("address");
        let recorder = RecordingServer::start(
            format!("http://{closed}"),
            client(),
            &CassetteConfig::default(),
        )
        .await
        .expect("recorder starts");
        let error = post(
            &client(),
            format!("{}/v1/messages", recorder.uri()),
            &[],
            "",
        )
        .await
        .expect_err("upstream unreachable");
        assert_eq!(error.status(), Some(StatusCode::BAD_GATEWAY));
        let tape = recorder.finish();
        assert_eq!(tape.interactions.len(), 1);
        assert_eq!(tape.interactions[0].response.status, 502);

        let server = ReplayServer::start(tape, &config(MatchMode::Strict))
            .await
            .expect("starts");
        let HttpError::Status(status) =
            post(&client(), format!("{}/v1/messages", server.uri()), &[], "")
                .await
                .expect_err("replays the failure")
        else {
            panic!("expected a status error");
        };
        assert_eq!(status.status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            status
                .headers
                .get(CASSETTE_HEADER)
                .map(HeaderValue::as_bytes),
            Some(UPSTREAM_ERROR.as_bytes())
        );
        server.finish().expect("played");
    }
}

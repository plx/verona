//! WebSocket transport for provider invocations (#154, #586).
//!
//! [`WsClient::send`] upgrades over HTTP/1.1 and sends the adapter's exact
//! text message once. Each complete UTF-8 message becomes one [`SseEvent`]
//! with type `message` and an empty ID. Embedded newlines and SSE field
//! names are ordinary data. Use [`WsResponse::decode`] to reuse a provider's
//! [`SseDecoder`], sequence validation and partial-response handling.
//!
//! Connection, TLS, proxy and user agent settings come from [`HttpConfig`].
//! The first-byte budget covers the upgrade, write and first application
//! message. Subsequent messages each get the idle budget. Ping and pong
//! frames do not extend either deadline. No redirect, reconnect or replay
//! happens here. Dropping the stream drops its socket. Adapters that support
//! sequential turns can recover the connection with [`WsResponse::decode_turn`]
//! only after the entire successful response has been consumed.
//!
//! ```no_run
//! use futures::TryStreamExt;
//! use tokio_util::sync::CancellationToken;
//! use verona_provider::ws::WsClient;
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let client = WsClient::new(Default::default())?;
//! let response = client.send(
//!     "wss://provider.example/events".parse()?,
//!     http::HeaderMap::new(),
//!     r#"{"type":"response.create"}"#.into(),
//!     CancellationToken::new(),
//! ).await?;
//! let mut frames = response.into_events();
//! while let Some(frame) = frames.try_next().await? {
//!     // The adapter interprets the provider's payload in frame.data.
//!     # drop(frame);
//! }
//! # Ok(()) }
//! ```

use std::{error::Error, fmt, sync::Arc, time::Duration};

use futures::{
    SinkExt, StreamExt,
    stream::{self, BoxStream},
};
use http::{HeaderMap, HeaderName, StatusCode, header};
use reqwest::Url;
use tokio::time::Instant;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Role, WebSocketConfig, frame::coding::CloseCode},
    },
};
use tokio_util::sync::CancellationToken;
use verona_types::ProviderRequestId;
use verona_types::error::{ErrorChain, ForeignError};
use verona_types::time::{Clock, Timestamp};

use crate::{
    adapter::ProviderStream,
    error::{ErrorDetail, ProviderError},
    event::{DecodedResponse, ProviderEvent},
    http::{
        HttpClient, HttpConfig, HttpError, find_request_id, parse_retry_after, parse_should_retry,
        proxy::ProxyVariableError,
    },
    ratelimit::Reservation,
    sse::{
        DEFAULT_EVENT_TYPE, EventSource, SseDecoder, SseEvent, decode_with_completion,
        decoded_events,
    },
};

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// A reusable transport. Every response owns a separate upgraded connection.
#[derive(Clone)]
pub struct WsClient {
    http: HttpClient,
}

impl fmt::Debug for WsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsClient").finish_non_exhaustive()
    }
}

/// A request already sent, ready for the adapter to consume.
pub struct WsResponse {
    connection: WsConnection,
    cancel: CancellationToken,
    first: Option<Instant>,
    received: bool,
}

/// An authenticated socket between completed sequential turns. The next
/// payload must belong to the same deployment and credential scope.
pub struct WsConnection {
    socket: WebSocketStream<reqwest::Upgraded>,
    request_id: Option<ProviderRequestId>,
    first_byte: Option<Duration>,
    idle: Option<Duration>,
}

impl fmt::Debug for WsConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsConnection").finish_non_exhaustive()
    }
}

impl fmt::Debug for WsResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsResponse")
            .field("request_id", &self.connection.request_id)
            .finish_non_exhaustive()
    }
}

type Result<T> = std::result::Result<T, ProviderError>;

fn network(message: impl Into<String>, id: Option<&ProviderRequestId>) -> ProviderError {
    ProviderError::Network {
        detail: ErrorDetail {
            request_id: id.cloned(),
            ..ErrorDetail::new(message)
        },
        should_retry: None,
    }
}

/// The error for a connection that failed with `cause`. Its message ends with
/// the text of `cause` and its causes, as the adapters write an `HttpError`,
/// because an [`ErrorDetail`] has no source (#791).
///
/// A caller takes the URL out of a `reqwest` error first. The text of a
/// `tungstenite` error names a rule, a size or an I/O error, and never what
/// the peer sent.
fn failed(
    message: &'static str,
    cause: &(dyn Error + 'static),
    id: Option<&ProviderRequestId>,
) -> ProviderError {
    network(format!("{message}: {}", ErrorChain::new(cause)), id)
}

fn invalid(message: &'static str) -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail::new(message))
}

fn deadline(duration: Option<Duration>) -> Option<Instant> {
    duration.and_then(|limit| Instant::now().checked_add(limit))
}

async fn wait<T>(
    cancel: &CancellationToken,
    until: Option<Instant>,
    id: Option<&ProviderRequestId>,
    timeout: &'static str,
    task: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ProviderError::Cancelled),
        () = async {
            match until {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        } => Err(network(timeout, id)),
        result = task => result,
    }
}

impl WsClient {
    /// Use the shared HTTP configuration with a single HTTP/1.1 upgrade.
    ///
    /// # Errors
    /// Fails if the HTTP client rejects the configuration.
    #[expect(
        clippy::disallowed_methods,
        reason = "the builder goes straight into HttpClient, which applies the connect timeout, user agent and proxy settings"
    )]
    pub fn new(config: HttpConfig) -> std::result::Result<Self, HttpError> {
        let http =
            HttpClient::single_request_with(config, reqwest::Client::builder().http1_only())?;
        Ok(Self { http })
    }

    /// Reads the wall-clock time from `clock` instead of the system's, as
    /// [`HttpClient::with_clock`] does. A refused upgrade's `retry-after`
    /// date is measured against it.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.http = self.http.with_clock(clock);
        self
    }

    /// Send one adapter-prepared payload. Pass transport credentials only
    /// in `headers`. The transport supplies the WebSocket handshake fields.
    /// Model admission and retry decisions belong to the caller.
    ///
    /// # Errors
    /// Rejects invalid endpoints and conflicting headers, cancellation,
    /// expired deadlines, rejected upgrades and failed writes. Never includes
    /// the URL, headers, peer-supplied body or payload in the error message.
    pub async fn send(
        &self,
        url: Url,
        headers: HeaderMap,
        payload: String,
        cancel: CancellationToken,
    ) -> Result<WsResponse> {
        self.send_with_reservation(url, headers, payload, cancel, None)
            .await
    }

    /// Send one payload and reconcile a caller's admission reservation with
    /// the upgrade response, including when the server refuses the upgrade.
    /// No second reservation is made. Without a response the reservation
    /// drops normally, as on HTTP transport failure.
    ///
    /// # Errors
    /// As for [`Self::send`].
    pub async fn send_with_reservation(
        &self,
        url: Url,
        headers: HeaderMap,
        payload: String,
        cancel: CancellationToken,
        reservation: Option<Reservation>,
    ) -> Result<WsResponse> {
        let first = deadline(self.http.config().first_byte_timeout);
        let (socket, request_id) = wait(
            &cancel,
            first,
            None,
            "WebSocket upgrade timed out",
            self.upgrade(url, headers, reservation),
        )
        .await?;
        WsConnection {
            socket,
            request_id,
            first_byte: self.http.config().first_byte_timeout,
            idle: self.http.config().idle_timeout,
        }
        .send_until(payload, cancel, first)
        .await
    }

    async fn upgrade(
        &self,
        mut url: Url,
        headers: HeaderMap,
        reservation: Option<Reservation>,
    ) -> Result<(
        WebSocketStream<reqwest::Upgraded>,
        Option<ProviderRequestId>,
    )> {
        let scheme = match url.scheme() {
            "wss" => "https",
            "ws" => "http",
            _ => return Err(invalid("expected a ws or wss URL")),
        };
        if !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.set_scheme(scheme).is_err()
        {
            return Err(invalid("invalid WebSocket endpoint"));
        }
        if headers.keys().any(reserved) {
            return Err(invalid("reserved WebSocket handshake header"));
        }

        let key = generate_key();
        let response = self
            .http
            .reqwest()
            .get(url)
            .headers(headers)
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, &key)
            .send()
            .await
            .map_err(|error| match ProxyVariableError::find(&error) {
                Some(refused) => {
                    ProviderError::InvalidRequest(ErrorDetail::new(refused.to_string()))
                }
                None => failed("WebSocket connection failed", &error.without_url(), None),
            })?;
        let headers = response.headers();
        let now = self.http.clock().now();
        if let Some(reservation) = reservation {
            reservation.observe(response.status(), headers, now);
        }
        let request_id = find_request_id(headers, &self.http.config().request_id_headers);
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(rejected(response.status(), headers, request_id, now));
        }

        // A 101 alone does not bind this stream to the request. No extensions
        // or subprotocols were offered. See RFC 6455 sections 4.1 and 11.3.3.
        let mut values = headers.get_all(header::SEC_WEBSOCKET_ACCEPT).iter();
        let expected = derive_accept_key(key.as_bytes());
        if !has_token(headers, header::UPGRADE, "websocket")
            || !has_token(headers, header::CONNECTION, "upgrade")
            || values.next().is_none_or(|v| v != expected.as_str())
            || values.next().is_some()
            || headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
            || headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
        {
            return Err(network("invalid WebSocket handshake", request_id.as_ref()));
        }

        let upgraded = response.upgrade().await.map_err(|error| {
            let error = error.without_url();
            failed("WebSocket upgrade failed", &error, request_id.as_ref())
        })?;
        let config = WebSocketConfig::default()
            .max_frame_size(Some(MAX_MESSAGE_BYTES))
            .max_message_size(Some(MAX_MESSAGE_BYTES));
        let socket = WebSocketStream::from_raw_socket(upgraded, Role::Client, Some(config)).await;
        Ok((socket, request_id))
    }
}

fn reserved(name: &HeaderName) -> bool {
    name.as_str().starts_with("sec-websocket-")
        || matches!(
            *name,
            header::HOST
                | header::CONNECTION
                | header::UPGRADE
                | header::CONTENT_LENGTH
                | header::TRANSFER_ENCODING
        )
}

fn has_token(headers: &HeaderMap, name: HeaderName, expected: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|s| s.trim().eq_ignore_ascii_case(expected))
}

/// The error for a refused upgrade that arrived at `now`, by the
/// [default mapping](crate::error#status-mapping) alone. No body is read, so
/// there is no error code to refine it.
fn rejected(
    status: StatusCode,
    headers: &HeaderMap,
    request_id: Option<ProviderRequestId>,
    now: Timestamp,
) -> ProviderError {
    let detail = ErrorDetail {
        request_id,
        ..ErrorDetail::new("WebSocket upgrade rejected")
    };
    ProviderError::from_status(
        status,
        detail,
        parse_retry_after(headers, now),
        parse_should_retry(headers),
    )
}

impl WsConnection {
    /// Send one new payload without repeating the upgrade. This consumes the
    /// idle connection, so two requests cannot be in flight at the same time.
    ///
    /// # Errors
    /// Returns cancellation, timeout or a failed write. Never retries a turn.
    pub async fn send(self, payload: String, cancel: CancellationToken) -> Result<WsResponse> {
        let first = deadline(self.first_byte);
        self.send_until(payload, cancel, first).await
    }

    async fn send_until(
        mut self,
        payload: String,
        cancel: CancellationToken,
        first: Option<Instant>,
    ) -> Result<WsResponse> {
        let id = self.request_id.as_ref();
        wait(&cancel, first, id, "WebSocket write timed out", async {
            self.socket
                .send(Message::text(payload))
                .await
                .map_err(|error| failed("WebSocket write failed", &ForeignError::from(error), id))
        })
        .await?;
        Ok(WsResponse {
            connection: self,
            cancel,
            first,
            received: false,
        })
    }
}

impl WsResponse {
    /// Provider request identifier from the upgrade, if present.
    #[must_use]
    pub fn request_id(&self) -> Option<&ProviderRequestId> {
        self.connection.request_id.as_ref()
    }

    /// Decode through the same provider-specific interface as SSE. A failure
    /// after output preserves that output in [`ProviderError::StreamInterrupted`].
    pub fn decode(self, decoder: impl SseDecoder + Send + 'static) -> ProviderStream {
        let cancel = self.cancel.clone();
        decoded_events(decoder, self.into_events(), cancel)
    }

    /// Decode one sequential turn. Only a fully drained, successful stream
    /// returns the connection and the final response to `complete`. Cancelling,
    /// abandoning the stream or a decoder error drops the socket.
    pub fn decode_turn<'a>(
        self,
        decoder: impl SseDecoder + Send + 'a,
        complete: impl FnOnce(WsConnection, DecodedResponse) + Send + 'a,
    ) -> BoxStream<'a, Result<ProviderEvent>> {
        let cancel = self.cancel.clone();
        decode_with_completion(decoder, self, cancel, move |turn, response| {
            complete(turn.connection, response);
        })
    }

    /// Yield one raw event per complete text or UTF-8 binary message, up to
    /// 16 MiB each. A normal close ends the stream. Errors are terminal.
    pub fn into_events(self) -> BoxStream<'static, Result<SseEvent>> {
        stream::try_unfold(self, |mut response| async move {
            let event = response.receive().await?;
            Ok(event.map(|event| (event, response)))
        })
        .boxed()
    }

    async fn receive(&mut self) -> Result<Option<SseEvent>> {
        let (until, timeout) = if self.received {
            (deadline(self.connection.idle), "WebSocket stream stalled")
        } else {
            (self.first, "first WebSocket message timed out")
        };
        let id = self.connection.request_id.as_ref();
        let event = wait(
            &self.cancel,
            until,
            id,
            timeout,
            read(&mut self.connection.socket, id),
        )
        .await?;
        self.received = true;
        Ok(event)
    }
}

impl EventSource for WsResponse {
    async fn next_event(&mut self) -> Option<Result<SseEvent>> {
        self.receive().await.transpose()
    }
}

async fn read(
    socket: &mut WebSocketStream<reqwest::Upgraded>,
    id: Option<&ProviderRequestId>,
) -> Result<Option<SseEvent>> {
    loop {
        let message = match socket.next().await {
            Some(Ok(message)) => message,
            Some(Err(error)) => {
                return Err(failed(
                    "WebSocket read failed",
                    &ForeignError::from(error),
                    id,
                ));
            }
            // The connection had already ended, and it says no more than that.
            None => return Err(network("WebSocket read failed", id)),
        };
        match message {
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(frame) => {
                // Tungstenite queued the close reply while reading the frame.
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the stream has ended for the caller, whether or not the server reads this answer"
                )]
                let _ = socket.flush().await;
                if frame.is_some_and(|f| f.code != CloseCode::Normal) {
                    return Err(network("abnormal WebSocket close", id));
                }
                return Ok(None);
            }
            Message::Text(_) | Message::Binary(_) => {
                let data = message.into_text().map_err(|error| {
                    failed(
                        "non-UTF-8 WebSocket message",
                        &ForeignError::from(error),
                        id,
                    )
                })?;
                return Ok(Some(SseEvent {
                    event: DEFAULT_EVENT_TYPE.into(),
                    data: data.to_string(),
                    id: String::new(),
                }));
            }
            Message::Frame(_) => return Err(network("unexpected raw WebSocket frame", id)),
        }
    }
}

#[cfg(test)]
mod tests;

//! Bounded HTTP transport for public OAuth clients (#199).

use std::{io::Read, time::Duration};

use oauth2::{HttpRequest, HttpResponse};
use verona_provider::http::{BlockingHttpClient, HttpConfig, is_refused};

use super::{OAuthError, TransportFailure};

/// The most time one token endpoint request may take, from connecting until
/// its body has been read.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Verona's blocking client policy (connect timeout, user agent, proxy) for
/// `oauth2`'s synchronous interface. Redirects are off, so a request and the
/// grant it carries reach only the checked endpoint.
pub(super) struct Http(BlockingHttpClient);

impl From<TransportFailure> for OAuthError {
    fn from(failure: TransportFailure) -> Self {
        Self::Transport(failure)
    }
}

/// The kind of a failed request. The error itself can hold the endpoint's URL.
impl From<&reqwest::Error> for TransportFailure {
    fn from(error: &reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::TimedOut
        } else if error.is_builder() {
            Self::Build
        } else if is_refused(error) {
            Self::Refused
        } else if error.is_connect() {
            Self::Connect
        } else {
            Self::Interrupted
        }
    }
}

impl Http {
    /// Fails at once if the client would refuse every request because it
    /// cannot read a proxy variable, so nobody signs in for nothing.
    #[expect(
        clippy::map_err_ignore,
        reason = "an HttpError can hold a proxy's URL, and Verona's own configuration builds a client unless TLS does not start"
    )]
    pub(super) fn new() -> Result<Self, OAuthError> {
        let config = HttpConfig::default();
        config.proxy.check()?;
        let client = BlockingHttpClient::new(config, reqwest::redirect::Policy::none(), TIMEOUT)
            .map_err(|_| TransportFailure::Build)?;
        Ok(Self(client))
    }
}

impl oauth2::SyncHttpClient for Http {
    type Error = OAuthError;

    fn call(&self, request: HttpRequest) -> Result<HttpResponse, Self::Error> {
        const LIMIT: u64 = 1024 * 1024;
        let (parts, body) = request.into_parts();
        let response = self
            .0
            .request(parts.method, parts.uri.to_string())
            .headers(parts.headers)
            .body(body)
            .send()
            .map_err(|error| TransportFailure::from(&error))?;
        let status = response.status();
        if status.is_server_error()
            || matches!(
                status,
                reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::REQUEST_TIMEOUT
            )
        {
            return Err(OAuthError::Unavailable);
        }
        let headers = response.headers().clone();
        let mut bytes = Vec::new();
        response
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| {
                error
                    .get_ref()
                    .and_then(|cause| cause.downcast_ref::<reqwest::Error>())
                    .map_or(TransportFailure::Interrupted, TransportFailure::from)
            })?;
        if bytes.len() as u64 > LIMIT {
            return Err(TransportFailure::TooLarge.into());
        }
        let mut result = HttpResponse::new(bytes);
        *result.status_mut() = status;
        *result.headers_mut() = headers;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Write, net::TcpListener, thread};

    use oauth2::SyncHttpClient;
    use verona_types::error::ErrorChain;

    use super::*;

    /// Posts a token to a server that sends `answer` and then closes the
    /// connection or, with `hold`, waits until the client gives up.
    fn failure(answer: &[u8], hold: bool, limit: Duration) -> OAuthError {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let redirects = reqwest::redirect::Policy::none();
        let http = Http(BlockingHttpClient::new(HttpConfig::default(), redirects, limit).unwrap());
        let request = oauth2::http::Request::post(format!("http://{address}/private?private"))
            .body(b"token=private-token".to_vec())
            .unwrap();
        thread::scope(|scope| {
            scope.spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                assert_ne!(socket.read(&mut [0; 4096]).unwrap(), 0);
                // The client can stop reading before the end of the answer.
                drop(socket.write_all(answer));
                if hold {
                    drop(std::io::copy(&mut socket, &mut std::io::sink()));
                }
            });
            let error = http.call(request).unwrap_err();
            // Closes the connection for a server that holds it.
            drop(http);
            error
        })
    }

    #[test]
    fn a_failed_request_says_why_without_the_url_the_token_or_the_answer() {
        const LONG: Duration = Duration::from_secs(20);
        const SHORT: Duration = Duration::from_millis(500);
        let large = [
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".as_slice(),
            &b"private ".repeat(150_000),
        ]
        .concat();
        let cut = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nprivate".as_slice();
        for (answer, hold, limit, reason) in [
            (large.as_slice(), false, LONG, "the response is too large"),
            (cut, false, LONG, "the connection failed"),
            (b"", false, LONG, "the connection failed"),
            (cut, true, SHORT, "the server did not answer in time"),
            (b"", true, SHORT, "the server did not answer in time"),
        ] {
            let error = failure(answer, hold, limit);
            assert_eq!(
                ErrorChain::new(&error).to_string(),
                format!("the request to the OAuth endpoint failed: {reason}")
            );
            assert!(!format!("{error:?}").contains("private"), "{error:?}");
        }
    }

    #[test]
    fn token_requests_have_a_connect_timeout_and_a_total_bound() {
        let http = Http::new().unwrap();
        assert_eq!(http.0.config().connect_timeout, Duration::from_secs(10));
        let request = http
            .0
            .request(reqwest::Method::POST, "https://issuer.example/token")
            .build()
            .unwrap();
        assert_eq!(request.timeout(), Some(&Duration::from_secs(20)));
    }
}

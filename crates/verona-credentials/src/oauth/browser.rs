//! Browser authorization through a loopback-only callback (#199).

use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

use super::{OAuthClient, OAuthError, http, sign_in_error};
use oauth2::{
    AuthUrl, AuthorizationCode, CsrfToken, PkceCodeChallenge, RedirectUrl, Scope,
    basic::BasicTokenResponse,
};
use url::Url;
use verona_types::{HttpEndpoint, endpoint::OAuthUrl};

pub(super) const CALLBACK: &str = "/oauth/callback";
const MAX_HEADERS: usize = 16 * 1024;

pub(super) fn authorize(
    client: &OAuthClient,
    authorization_url: HttpEndpoint<OAuthUrl>,
    active: &impl Fn() -> bool,
    present: impl FnOnce(&Url) -> Result<(), OAuthError>,
) -> Result<BasicTokenResponse, OAuthError> {
    let transport = http::Http::new()?;
    let endpoint = AuthUrl::from_url(authorization_url.into_url());
    let listener =
        TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).map_err(OAuthError::Callback)?;
    listener
        .set_nonblocking(true)
        .map_err(OAuthError::Callback)?;
    let address = listener.local_addr().map_err(OAuthError::Callback)?;
    let callback = RedirectUrl::new(format!("http://{address}{CALLBACK}"))
        .map_err(|error| OAuthError::Callback(io::Error::other(error)))?;
    let client_id = client
        .base()
        .set_auth_uri(endpoint)
        .set_redirect_uri(callback);
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let mut auth = client_id
        .authorize_url(CsrfToken::new_random)
        .set_pkce_challenge(challenge);
    if let Some(resource) = &client.resource {
        auth = auth.add_extra_param("resource", resource);
    }
    for scope in &client.scopes {
        auth = auth.add_scope(Scope::new(scope.clone()));
    }
    let (url, state) = auth.url();
    if !active() {
        return Err(OAuthError::Cancelled);
    }
    present(&url)?;
    let expected = client
        .response_issuer
        .as_ref()
        .map(|(issuer, required)| (issuer.as_str(), *required));
    let code = wait(
        &listener,
        address,
        &state,
        expected,
        Duration::from_secs(300),
        active,
    )?;
    let mut exchange = client_id
        .exchange_code(AuthorizationCode::new(code))
        .set_pkce_verifier(verifier);
    if let Some(resource) = &client.resource {
        exchange = exchange.add_extra_param("resource", resource);
    }
    exchange.request(&transport).map_err(sign_in_error)
}

#[expect(
    clippy::disallowed_methods,
    reason = "a blocking wait paced by thread::sleep and socket timeouts, which follow std's clock (#762)"
)]
fn wait(
    listener: &TcpListener,
    address: SocketAddr,
    state: &CsrfToken,
    expected_issuer: Option<(&str, bool)>,
    timeout: Duration,
    active: &impl Fn() -> bool,
) -> Result<String, OAuthError> {
    // This wait blocks its thread: it sleeps between accepts, and
    // `parse_callback` bounds each read with a socket timeout. So the
    // deadline is std's `Instant`, which those follow. Under tokio's paused
    // test clock a `tokio::time::Instant` deadline would never arrive.
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !active() {
            return Err(OAuthError::Cancelled);
        }
        let (mut socket, _) = match listener.accept() {
            Ok(stream) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
                continue;
            }
            Err(error) => return Err(OAuthError::Callback(error)),
        };
        #[expect(
            clippy::let_underscore_must_use,
            reason = "without the timeout this short answer still fits in the socket buffer"
        )]
        let _ = socket.set_write_timeout(Some(Duration::from_secs(1)));
        let outcome = parse_callback(&mut socket, address, state, expected_issuer, deadline);
        let (status, body) = match &outcome {
            Some(Ok(_) | Err(OAuthError::Denied)) => ("200 OK", "You may return to Verona."),
            _ => ("400 Bad Request", "Invalid callback."),
        };
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the browser may be gone, and the sign-in does not depend on this answer"
        )]
        let _ = write!(
            socket,
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        if let Some(result) = outcome {
            return result;
        }
    }
    Err(OAuthError::Timeout)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the read deadline for socket timeouts, which follow std's clock (#762)"
)]
fn parse_callback(
    socket: &mut TcpStream,
    address: SocketAddr,
    state: &CsrfToken,
    expected_issuer: Option<(&str, bool)>,
    deadline: Instant,
) -> Option<Result<String, OAuthError>> {
    // On macOS the accepted stream inherits nonblocking mode from the
    // listener. Let the bounded reads below wait for the browser's bytes,
    // including headers that arrive in a later write (#646).
    socket.set_nonblocking(false).ok()?;
    let mut headers = Vec::new();
    let mut chunk = [0; 1024];
    while !headers.windows(4).any(|part| part == b"\r\n\r\n") {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        socket
            .set_read_timeout(Some(remaining.min(Duration::from_secs(1))))
            .ok()?;
        let read = socket.read(&mut chunk).ok()?;
        if read == 0 || headers.len() + read > MAX_HEADERS {
            return None;
        }
        headers.extend_from_slice(&chunk[..read]);
    }
    let mut lines = std::str::from_utf8(&headers).ok()?.split("\r\n");
    let target = lines
        .next()?
        .strip_prefix("GET ")?
        .strip_suffix(" HTTP/1.1")?;
    let query = target.strip_prefix(CALLBACK)?.strip_prefix('?')?;
    let mut hosts = lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.eq_ignore_ascii_case("host"));
    if hosts.next()?.1.trim() != address.to_string() || hosts.next().is_some() {
        return None;
    }
    let (mut received, mut code, mut error, mut issuer) = (None, None, None, None);
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let slot = match key.as_ref() {
            "state" => &mut received,
            "code" => &mut code,
            "error" => &mut error,
            "iss" => &mut issuer,
            _ => continue,
        };
        if slot.replace(value.into_owned()).is_some() {
            return None;
        }
    }
    if &CsrfToken::new(received?) != state {
        return None;
    }
    if let Some((expected, required)) = expected_issuer
        && issuer
            .as_deref()
            .map_or(required, |found| found != expected)
    {
        return Some(Err(OAuthError::Exchange));
    }
    match (code, error) {
        (Some(code), None) if !code.is_empty() => Some(Ok(code)),
        (None, Some(_)) => Some(Err(OAuthError::Denied)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    //! Browser timing on accepted loopback connections (#646).

    use super::*;
    use std::sync::mpsc::{self, RecvTimeoutError};

    fn connection() -> (TcpStream, TcpStream, SocketAddr) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let browser = TcpStream::connect(address).unwrap();
        let (socket, _) = listener.accept().unwrap();
        // Reproduce the mode inherited from the listener on macOS, even
        // on platforms where the accepted stream would start out blocking.
        socket.set_nonblocking(true).unwrap();
        (browser, socket, address)
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "parse_callback takes a std::time::Instant deadline"
    )]
    fn a_browser_can_finish_the_headers_after_connecting() {
        let (mut browser, mut socket, address) = connection();
        let state = CsrfToken::new("fixture".to_owned());
        write!(
            browser,
            "GET {CALLBACK}?state=fixture&error=access_denied HTTP/1.1\r\n"
        )
        .unwrap();
        let (send, received) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let reply = parse_callback(&mut socket, address, &state, None, deadline);
                send.send(matches!(reply, Some(Err(OAuthError::Denied))))
                    .unwrap();
            });
            assert_eq!(
                received.recv_timeout(Duration::from_millis(50)),
                Err(RecvTimeoutError::Timeout)
            );
            write!(browser, "Host: {address}\r\n\r\n").unwrap();
            assert!(received.recv_timeout(Duration::from_secs(5)).unwrap());
        });
    }

    /// A socket that cannot accept connections stands in for a listener that fails.
    #[cfg(unix)]
    #[test]
    fn a_listener_that_fails_keeps_the_systems_error() {
        let socket = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let address = socket.local_addr().unwrap();
        let listener = TcpListener::from(std::os::fd::OwnedFd::from(socket));
        let system = listener.accept().unwrap_err().to_string();
        let state = CsrfToken::new("private-state".to_owned());
        let limit = Duration::from_secs(5);
        let error = wait(&listener, address, &state, None, limit, &|| true).unwrap_err();
        assert_eq!(
            verona_types::error::ErrorChain::new(&error).to_string(),
            format!("could not receive the OAuth callback on loopback: {system}")
        );
        assert!(!format!("{error:?}").contains("private"), "{error:?}");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "parse_callback takes a std::time::Instant deadline"
    )]
    fn an_idle_connection_uses_the_remaining_callback_budget() {
        let (_browser, mut socket, address) = connection();
        let state = CsrfToken::new("fixture".to_owned());
        let deadline = Instant::now() + Duration::from_millis(80);
        assert!(parse_callback(&mut socket, address, &state, None, deadline).is_none());
        let limit = socket.read_timeout().unwrap().unwrap();
        assert!(limit <= Duration::from_millis(100), "{limit:?}");
    }
}

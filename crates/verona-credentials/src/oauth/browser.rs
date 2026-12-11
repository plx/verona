//! Browser authorization through a loopback-only callback (#199).

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

use super::{OAuthClient, OAuthError, http};
use oauth2::{
    AuthUrl, AuthorizationCode, CsrfToken, PkceCodeChallenge, RedirectUrl, Scope,
    basic::BasicTokenResponse,
};
use url::Url;

const CALLBACK: &str = "/oauth/callback";
const MAX_HEADERS: usize = 16 * 1024;

pub(super) fn authorize(
    client: &OAuthClient,
    authorization_url: &str,
    present: impl FnOnce(&Url) -> Result<(), OAuthError>,
) -> Result<BasicTokenResponse, OAuthError> {
    let endpoint = AuthUrl::from_url(http::endpoint(authorization_url)?);
    let listener =
        TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).map_err(|_| OAuthError::Callback)?;
    listener
        .set_nonblocking(true)
        .map_err(|_| OAuthError::Callback)?;
    let address = listener.local_addr().map_err(|_| OAuthError::Callback)?;
    let callback = RedirectUrl::new(format!("http://{address}{CALLBACK}"))
        .map_err(|_| OAuthError::Callback)?;
    let client_id = client
        .base()
        .set_auth_uri(endpoint)
        .set_redirect_uri(callback);
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let mut auth = client_id
        .authorize_url(CsrfToken::new_random)
        .set_pkce_challenge(challenge);
    for scope in &client.scopes {
        auth = auth.add_scope(Scope::new(scope.clone()));
    }
    let (url, state) = auth.url();
    present(&url)?;
    let code = wait(&listener, address, &state, Duration::from_secs(300))?;
    client_id
        .exchange_code(AuthorizationCode::new(code))
        .set_pkce_verifier(verifier)
        .request(&http::Http::new()?)
        .map_err(|_| OAuthError::Exchange)
}

fn wait(
    listener: &TcpListener,
    address: SocketAddr,
    state: &CsrfToken,
    timeout: Duration,
) -> Result<String, OAuthError> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let (mut socket, _) = match listener.accept() {
            Ok(stream) => stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
                continue;
            }
            Err(_) => return Err(OAuthError::Callback),
        };
        let _ = socket.set_write_timeout(Some(Duration::from_secs(1)));
        let outcome = parse_callback(&mut socket, address, state, deadline);
        let (status, body) = if outcome.is_some() {
            ("200 OK", "You may return to Verona.")
        } else {
            ("400 Bad Request", "Invalid callback.")
        };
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

fn parse_callback(
    socket: &mut TcpStream,
    address: SocketAddr,
    state: &CsrfToken,
    deadline: Instant,
) -> Option<Result<String, OAuthError>> {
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
    let (mut received, mut code, mut error) = (None, None, None);
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let slot = match key.as_ref() {
            "state" => &mut received,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        if slot.replace(value.into_owned()).is_some() {
            return None;
        }
    }
    if &CsrfToken::new(received?) != state {
        return None;
    }
    match (code, error) {
        (Some(code), None) if !code.is_empty() => Some(Ok(code)),
        (None, Some(_)) => Some(Err(OAuthError::Denied)),
        _ => None,
    }
}

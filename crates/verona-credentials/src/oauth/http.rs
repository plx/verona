//! Bounded HTTP transport for public OAuth clients (#199).

use std::{io::Read, time::Duration};

use oauth2::{HttpRequest, HttpResponse};
use url::{Host, Url};
use verona_provider::http::{BlockingHttpClient, HttpConfig};

use super::OAuthError;

pub(super) fn endpoint(raw: &str) -> Result<Url, OAuthError> {
    let url = Url::parse(raw).map_err(|_| OAuthError::Endpoint)?;
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "https" || url.scheme() == "http" && loopback)
    {
        return Err(OAuthError::Endpoint);
    }
    Ok(url)
}

/// The most time one token endpoint request may take, from connecting until
/// its body has been read.
const TIMEOUT: Duration = Duration::from_secs(20);

/// Verona's blocking client policy (connect timeout, user agent, proxy) for
/// `oauth2`'s synchronous interface. Redirects are off, so a request and the
/// grant it carries reach only the checked endpoint.
pub(super) struct Http(BlockingHttpClient);

impl Http {
    #[expect(
        clippy::disallowed_methods,
        reason = "#749 builds the blocking OAuth client through HttpClient's policy"
    )]
    pub(super) fn new() -> Result<Self, OAuthError> {
        let client = BlockingHttpClient::new(
            HttpConfig::default(),
            reqwest::redirect::Policy::none(),
            TIMEOUT,
        )
        .map_err(|_| OAuthError::Transport)?;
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
            .map_err(|_| OAuthError::Transport)?;
        let status = response.status();
        if status.is_server_error()
            || matches!(
                status,
                reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::REQUEST_TIMEOUT
            )
        {
            return Err(OAuthError::Unavailable);
        }
        let mut result = oauth2::http::Response::builder().status(response.status());
        *result.headers_mut().ok_or(OAuthError::Transport)? = response.headers().clone();
        let mut bytes = Vec::new();
        response
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| OAuthError::Transport)?;
        if bytes.len() as u64 > LIMIT {
            return Err(OAuthError::Transport);
        }
        result.body(bytes).map_err(|_| OAuthError::Transport)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

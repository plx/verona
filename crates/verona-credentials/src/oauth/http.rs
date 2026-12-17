//! Bounded HTTP transport for public OAuth clients (#199).

use std::{io::Read, time::Duration};

use oauth2::{HttpRequest, HttpResponse};
use reqwest::blocking::Client;
use url::{Host, Url};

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

pub(super) struct Http(Client);

impl Http {
    #[expect(
        clippy::disallowed_methods,
        reason = "#749 builds the blocking OAuth client through HttpClient's policy"
    )]
    pub(super) fn new() -> Result<Self, OAuthError> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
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

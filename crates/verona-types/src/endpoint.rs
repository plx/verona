//! Configured HTTP endpoints and the policy each caller requires (#768).
//!
//! # Rules
//!
//! - Parse text once at the boundary. Carry the policy with the parsed URL.
//! - Accept only HTTP(S) with an explicit host and no user name or password.
//! - Serialize the normalized URL as a string. Debug output hides queries and
//!   fragments. Errors never quote the input, which may include credentials.

use std::{fmt, marker::PhantomData, str::FromStr};

use serde::{Deserialize, Serialize};
use url::{Host, Position, Url};

/// Where a policy permits unencrypted HTTP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlainHttp {
    /// Require HTTPS.
    Never,
    /// Permit HTTP only on a [loopback host](is_loopback).
    Loopback,
    /// Allow HTTP on any host.
    Always,
}

/// Restrictions on an HTTP endpoint, additional to the shared URL rules.
pub trait EndpointPolicy: Clone {
    /// Which hosts may use plain HTTP.
    const HTTP: PlainHttp;
    /// Whether a query string is permitted.
    const QUERY: bool = false;
    /// Whether a fragment is permitted.
    const FRAGMENT: bool = false;

    /// Check spelling restrictions before URL parsing can discard input,
    /// such as control characters. A policy applied to an already parsed
    /// root receives its normalized spelling.
    ///
    /// # Errors
    /// Returns the rule the endpoint violates.
    fn check_text(_input: &str) -> Result<(), InvalidEndpoint> {
        Ok(())
    }

    /// Check restrictions specific to this service.
    ///
    /// # Errors
    /// Returns the rule the endpoint violates.
    fn check(_url: &Url) -> Result<(), InvalidEndpoint> {
        Ok(())
    }
}

/// Anthropic, Responses and Chat APIs, including local decision backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ApiRoot;

impl EndpointPolicy for ApiRoot {
    const HTTP: PlainHttp = PlainHttp::Always;
}

/// HTTP hooks allow a query but never a fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HookUrl;

impl EndpointPolicy for HookUrl {
    const HTTP: PlainHttp = PlainHttp::Always;
    const QUERY: bool = true;
}

/// MCP server declarations historically permit both queries and fragments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct McpServerUrl;

impl EndpointPolicy for McpServerUrl {
    const HTTP: PlainHttp = PlainHttp::Always;
    const QUERY: bool = true;
    const FRAGMENT: bool = true;
}

/// Gemini and Azure roots. Azure also validates its resource host grammar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TlsOrLoopback;

impl EndpointPolicy for TlsOrLoopback {
    const HTTP: PlainHttp = PlainHttp::Loopback;
}

/// OAuth endpoints may include a provider's query parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OAuthUrl;

impl EndpointPolicy for OAuthUrl {
    const HTTP: PlainHttp = TlsOrLoopback::HTTP;
    const QUERY: bool = true;
}

/// A local model server's versioned API root. HTTPS must also stay local.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LocalApiRoot;

impl EndpointPolicy for LocalApiRoot {
    const HTTP: PlainHttp = PlainHttp::Loopback;

    fn check(url: &Url) -> Result<(), InvalidEndpoint> {
        if !is_loopback(url) {
            return Err(InvalidEndpoint::Loopback);
        }
        if !matches!(url.path(), "/v1" | "/v1/") {
            return Err(InvalidEndpoint::LocalPath);
        }
        Ok(())
    }
}

/// The full OTLP/HTTP traces endpoint, including its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Otlp;

impl EndpointPolicy for Otlp {
    const HTTP: PlainHttp = PlainHttp::Always;
}

/// A loopback host is a loopback IP literal or exactly `localhost`
/// (ASCII case-insensitive). No DNS lookup is involved.
#[must_use]
pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// Why an endpoint failed validation. No variant stores the supplied URL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidEndpoint {
    /// A configuration field supplied another type in place of URL text.
    #[error("expected an endpoint URL string")]
    ExpectedString,
    /// An argument did not contain UTF-8 text.
    #[error("endpoint must be valid UTF-8")]
    Encoding,
    /// The URL parser rejected the input.
    #[error("invalid endpoint URL")]
    Parse(#[from] url::ParseError),
    /// The scheme must be HTTP or HTTPS.
    #[error("expected an HTTP or HTTPS endpoint")]
    Scheme,
    /// The authority must include a host.
    #[error("expected an explicit host after ://")]
    Host,
    /// Credentials belong outside the endpoint.
    #[error("endpoint must not include a user name or password")]
    Credentials,
    /// This policy forbids a query.
    #[error("endpoint must not include a query")]
    Query,
    /// This policy forbids a fragment.
    #[error("endpoint must not include a fragment")]
    Fragment,
    /// Plain HTTP is forbidden.
    #[error("endpoint must use HTTPS")]
    Https,
    /// Plain HTTP is permitted only on loopback.
    #[error("endpoint must use HTTPS outside loopback")]
    HttpsRequiredOffLoopback,
    /// Local discovery never connects to remote endpoints.
    #[error("expected a loopback host")]
    Loopback,
    /// Local servers use the versioned API root.
    #[error("expected a local API root ending in /v1")]
    LocalPath,
    /// A search endpoint must obey the web tools' URL limits.
    #[error("expected a web URL within the length limit and without control characters")]
    WebText,
    /// A web destination must have a concrete host.
    #[error("expected a web host without wildcards or empty labels")]
    WebHost,
}

/// An HTTP(S) endpoint validated for the service named by `P`.
///
/// Call [`Self::as_str`] explicitly when the full URL is needed. A query may
/// contain private data, so this type has no `Display` implementation.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String", bound = "")]
pub struct HttpEndpoint<P: EndpointPolicy> {
    url: Url,
    policy: PhantomData<P>,
}

impl<P: EndpointPolicy> HttpEndpoint<P> {
    /// Validate a configured URL under this policy.
    ///
    /// # Errors
    /// Returns the first failed endpoint rule without quoting the input.
    pub fn new(input: &str) -> Result<Self, InvalidEndpoint> {
        P::check_text(input)?;
        let url = Url::parse(input)?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(InvalidEndpoint::Scheme);
        }
        // WHATWG parsing repairs `http:///x` to `http://x/`. Check the original
        // authority before accepting a host supplied by that repair.
        let authority = input
            .split_once(':')
            .and_then(|(_, rest)| rest.strip_prefix("//"))
            .map(|rest| rest.split(['/', '\\', '?', '#']).next().unwrap_or_default());
        if authority.is_none_or(|host| host.trim().is_empty()) {
            return Err(InvalidEndpoint::Host);
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(InvalidEndpoint::Credentials);
        }
        Self::check_policy(url)
    }

    fn check_policy(url: Url) -> Result<Self, InvalidEndpoint> {
        if !P::QUERY && url.query().is_some() {
            return Err(InvalidEndpoint::Query);
        }
        if !P::FRAGMENT && url.fragment().is_some() {
            return Err(InvalidEndpoint::Fragment);
        }
        if url.scheme() == "http" {
            match P::HTTP {
                PlainHttp::Never => return Err(InvalidEndpoint::Https),
                PlainHttp::Loopback if !is_loopback(&url) => {
                    return Err(InvalidEndpoint::HttpsRequiredOffLoopback);
                }
                PlainHttp::Always | PlainHttp::Loopback => {}
            }
        }
        P::check(&url)?;
        Ok(Self {
            url,
            policy: PhantomData,
        })
    }

    /// The normalized URL, including any query or fragment.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    /// Borrow the parsed URL without permitting changes to the endpoint.
    #[must_use]
    pub const fn as_url(&self) -> &Url {
        &self.url
    }

    /// Consume the endpoint to build a request URL.
    #[must_use]
    pub fn into_url(self) -> Url {
        self.url
    }
}

impl HttpEndpoint<ApiRoot> {
    /// Check an already parsed provider root against a narrower policy,
    /// such as [`LocalApiRoot`] when a host selects a local server profile.
    ///
    /// # Errors
    /// Returns the first policy violation without quoting the URL.
    pub fn for_policy<P: EndpointPolicy>(self) -> Result<HttpEndpoint<P>, InvalidEndpoint> {
        P::check_text(self.url.as_str())?;
        HttpEndpoint::check_policy(self.url)
    }

    /// Append path segments after any existing proxy prefix.
    ///
    /// # Errors
    /// Returns an error if the URL cannot hold path segments.
    pub fn append<'a>(
        mut self,
        segments: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, InvalidEndpoint> {
        self.url
            .path_segments_mut()
            .map_err(|()| InvalidEndpoint::Host)?
            .pop_if_empty()
            .extend(segments);
        Ok(self)
    }
}

impl From<HttpEndpoint<TlsOrLoopback>> for HttpEndpoint<ApiRoot> {
    fn from(endpoint: HttpEndpoint<TlsOrLoopback>) -> Self {
        Self {
            url: endpoint.url,
            policy: PhantomData,
        }
    }
}

impl TryFrom<HttpEndpoint<LocalApiRoot>> for HttpEndpoint<ApiRoot> {
    type Error = InvalidEndpoint;

    fn try_from(endpoint: HttpEndpoint<LocalApiRoot>) -> Result<Self, Self::Error> {
        let mut url = endpoint.url;
        if url.host_str() == Some("localhost") {
            // Pin the local connection to a literal, even if DNS is overridden.
            url.set_ip_host(std::net::Ipv4Addr::LOCALHOST.into())
                .map_err(|()| InvalidEndpoint::Host)?;
        }
        Ok(Self {
            url,
            policy: PhantomData,
        })
    }
}

impl<P: EndpointPolicy> fmt::Debug for HttpEndpoint<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.url[..Position::AfterPath])?;
        if self.url.query().is_some() {
            f.write_str("?<redacted>")?;
        }
        if self.url.fragment().is_some() {
            f.write_str("#<redacted>")?;
        }
        Ok(())
    }
}

impl<P: EndpointPolicy> FromStr for HttpEndpoint<P> {
    type Err = InvalidEndpoint;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::new(input)
    }
}

impl<P: EndpointPolicy> TryFrom<&str> for HttpEndpoint<P> {
    type Error = InvalidEndpoint;

    fn try_from(input: &str) -> Result<Self, Self::Error> {
        Self::new(input)
    }
}

impl<P: EndpointPolicy> TryFrom<String> for HttpEndpoint<P> {
    type Error = InvalidEndpoint;

    fn try_from(input: String) -> Result<Self, Self::Error> {
        Self::new(&input)
    }
}

impl<P: EndpointPolicy> From<HttpEndpoint<P>> for String {
    fn from(value: HttpEndpoint<P>) -> Self {
        value.url.into()
    }
}

/// A constructor accepts either an already checked endpoint or
/// borrowed text that it validates under exactly the same policy.
pub trait IntoEndpoint<P: EndpointPolicy> {
    /// Return the checked endpoint.
    ///
    /// # Errors
    /// Returns the rule a text input violates.
    fn into_endpoint(self) -> Result<HttpEndpoint<P>, InvalidEndpoint>;
}

impl<P: EndpointPolicy> IntoEndpoint<P> for HttpEndpoint<P> {
    fn into_endpoint(self) -> Result<Self, InvalidEndpoint> {
        Ok(self)
    }
}

impl<P: EndpointPolicy, T: AsRef<str> + ?Sized> IntoEndpoint<P> for &T {
    fn into_endpoint(self) -> Result<HttpEndpoint<P>, InvalidEndpoint> {
        HttpEndpoint::new(self.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct StrictTls;

    impl EndpointPolicy for StrictTls {
        const HTTP: PlainHttp = PlainHttp::Never;
        const QUERY: bool = true;
        const FRAGMENT: bool = true;
    }

    #[test]
    fn malformed_authorities_and_credentials_are_rejected_without_echoing_input() {
        for raw in [
            "http:///x",
            "https://",
            "http:/x/https://other",
            "http:\\example.org",
            "file:///private",
            "https://private@host",
            "https://user:private@host",
            "https://host:private",
            "https://host?private",
            "https://host#private",
        ] {
            let err = HttpEndpoint::<ApiRoot>::try_from(raw).unwrap_err();
            assert!(
                !format!("{err:?} {}", crate::error::ErrorChain::new(&err)).contains("private")
            );
            let json = serde_json::to_string(raw).unwrap();
            assert!(serde_json::from_str::<HttpEndpoint<ApiRoot>>(&json).is_err());
        }
    }

    #[test]
    fn policy_controls_query_fragment_and_plain_http_at_every_boundary() {
        #[derive(Serialize, Deserialize)]
        struct Settings {
            endpoint: HttpEndpoint<StrictTls>,
        }

        let raw = "https://EXAMPLE.org:8443/proxy?private#token";
        let normalized = "https://example.org:8443/proxy?private#token";
        let checked: HttpEndpoint<StrictTls> = raw.parse().unwrap();
        assert_eq!(checked.as_url().as_str(), normalized);
        assert_eq!(
            format!("{checked:?}"),
            "https://example.org:8443/proxy?<redacted>#<redacted>"
        );
        assert_eq!(
            serde_json::to_string(&checked).unwrap(),
            format!("\"{normalized}\"")
        );
        assert!(matches!(
            HttpEndpoint::<StrictTls>::new("http://localhost"),
            Err(InvalidEndpoint::Https)
        ));
        assert!(matches!(
            HttpEndpoint::<ApiRoot>::new(raw),
            Err(InvalidEndpoint::Query)
        ));
        assert!(matches!(
            HttpEndpoint::<ApiRoot>::new("https://host#"),
            Err(InvalidEndpoint::Fragment)
        ));
        let settings: Settings = toml::from_str(&format!("endpoint = '{raw}'")).unwrap();
        assert_eq!(settings.endpoint, checked);
        assert!(toml::to_string(&settings).unwrap().contains(normalized));
        assert!(toml::from_str::<Settings>("endpoint = 'http://localhost'").is_err());
    }

    #[test]
    fn changing_a_provider_root_policy_rechecks_its_host_and_path() {
        let remote = HttpEndpoint::<ApiRoot>::new("http://example.org/v1").unwrap();
        assert_eq!(
            remote.for_policy::<TlsOrLoopback>(),
            Err(InvalidEndpoint::HttpsRequiredOffLoopback)
        );
        let local = HttpEndpoint::<ApiRoot>::new("http://localhost/prefix").unwrap();
        assert_eq!(
            local.clone().for_policy::<LocalApiRoot>(),
            Err(InvalidEndpoint::LocalPath)
        );
        assert_eq!(
            local.for_policy::<TlsOrLoopback>().unwrap().as_str(),
            "http://localhost/prefix"
        );
    }

    #[test]
    fn local_profiles_pin_localhost_and_keep_even_https_on_loopback() {
        let local = HttpEndpoint::<LocalApiRoot>::new("http://LOCALHOST:8000/v1/").unwrap();
        let pinned: HttpEndpoint<ApiRoot> = local.try_into().unwrap();
        assert_eq!(pinned.as_str(), "http://127.0.0.1:8000/v1/");
        for host in ["localhost", "127.0.0.2", "[::1]"] {
            let raw = format!("http://{host}/v1");
            assert!(HttpEndpoint::<TlsOrLoopback>::new(&raw).is_ok());
            assert!(HttpEndpoint::<LocalApiRoot>::new(&raw).is_ok());
        }
        for host in ["localhost.", "localhost.evil", "192.0.2.1", "[::2]"] {
            let raw = format!("http://{host}/v1");
            assert!(HttpEndpoint::<ApiRoot>::new(&raw).is_ok());
            assert!(HttpEndpoint::<TlsOrLoopback>::new(&raw).is_err());
            assert!(HttpEndpoint::<LocalApiRoot>::new(&format!("https://{host}/v1")).is_err());
        }
    }
}

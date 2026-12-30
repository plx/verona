//! The proxy variables of the environment, what a client does when it cannot
//! read one, and how it reads the address in [`ProxyConfig::Url`].
//!
//! Owned by #1497.
//!
//! `reqwest` takes its proxies from `hyper-util`'s [`Matcher`], which drops a
//! value that it cannot read. The request then goes out without the proxy and
//! nobody learns of it. A person who must use a proxy cannot take such a
//! request back, so a client with [`ProxyConfig::Environment`] refuses to
//! connect instead, and its error names the variable. An unused client does no
//! harm, so it can still be built, and `verona doctor` asks
//! [`ProxyConfig::check`] before anything is sent.
//!
//! [`ProxyConfig::check`] asks the same `Matcher` whether it can read a value,
//! so it accepts none that the `Matcher` drops. It also refuses a value whose
//! user name or password the `Matcher` cuts in the wrong place (#1504). Only
//! the order of the names is repeated here. `tests/proxy_variables.rs` checks
//! it against the way that real requests take.

use std::env::VarError;
use std::error::Error;

use http::Uri;
use http::uri::Authority;
use hyper_util::client::proxy::matcher::Matcher;
use tower::filter::FilterLayer;
use verona_types::secret::{ExposeSecret, Secret};

use super::ProxyConfig;

/// Variables of the environment hold a proxy's address that cannot be read,
/// so a client that uses them connects to nothing.
///
/// It has the names alone. A value can hold a password.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "cannot read a proxy address in {}; correct the value or unset the variable",
    .names.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(" or ")
)]
pub struct ProxyVariableError {
    names: Vec<&'static str>,
}

impl ProxyVariableError {
    /// Finds this error behind the one that `reqwest` returns for a request
    /// that the client refused.
    #[must_use]
    pub fn find(error: &reqwest::Error) -> Option<&Self> {
        let mut cause = error.source();
        while let Some(error) = cause {
            if let Some(found) = error.downcast_ref() {
                return Some(found);
            }
            cause = error.source();
        }
        None
    }
}

impl ProxyConfig {
    /// Checks that a client with this setting can connect.
    ///
    /// Only [`Self::Environment`] reads the environment. A URL in
    /// [`Self::Url`] is checked when the client is built.
    ///
    /// # Errors
    ///
    /// Returns [`ProxyVariableError`] if `reqwest` would ignore a variable
    /// because it cannot read the value, or would take a part of a user name
    /// or password for the proxy's address.
    #[expect(
        clippy::disallowed_methods,
        reason = "reqwest reads these variables itself, so no caller can pass in what it finds"
    )]
    pub fn check(&self) -> Result<(), ProxyVariableError> {
        match self {
            Self::Environment => check(std::env::var),
            Self::Disabled | Self::Url(_) => Ok(()),
        }
    }
}

/// Looks the variables up as `Matcher::from_system` does. The first spelling
/// that is set to UTF-8 counts, even if it is empty. `ALL_PROXY` counts for a
/// scheme whose own variable gives no address.
fn check(
    lookup: impl Fn(&'static str) -> Result<String, VarError>,
) -> Result<(), ProxyVariableError> {
    // A CGI server puts a request's `Proxy` header in HTTP_PROXY, so the
    // matcher uses no variable at all in a CGI process.
    if !matches!(lookup("REQUEST_METHOD"), Err(VarError::NotPresent)) {
        return Ok(());
    }
    let mut names = Vec::new();
    let mut gives_address = |spellings: [&'static str; 2]| {
        for name in spellings {
            match lookup(name) {
                Ok(value) => {
                    let readable = is_readable(&value);
                    // An empty value turns the variable off on purpose.
                    if !readable && !value.is_empty() {
                        names.push(name);
                    }
                    return readable;
                }
                Err(VarError::NotUnicode(_)) => names.push(name),
                Err(VarError::NotPresent) => {}
            }
        }
        false
    };
    let https = gives_address(["HTTPS_PROXY", "https_proxy"]);
    let http = gives_address(["HTTP_PROXY", "http_proxy"]);
    if !(https && http) {
        gives_address(["ALL_PROXY", "all_proxy"]);
    }
    if names.is_empty() {
        Ok(())
    } else {
        Err(ProxyVariableError { names })
    }
}

/// The proxy at the address in [`ProxyConfig::Url`], or `None` if the address
/// cannot be read.
///
/// `reqwest` parses such an address as a URL first, and then gives the
/// normalized URL to the matcher. So that URL must pass [`is_readable`], as a
/// variable must. One difference is left. The URL parser ends the user name
/// and password at the last `@` and percent-encodes an earlier one. So a
/// password can have a plain `@` here, but not in a variable.
///
/// The parser also resolves `..` in the path. That can drop the `@` after a
/// password with a plain `/`, and then [`is_readable`] cannot see it. So the
/// proxy must also be the one that stands after the last `@` of the address as
/// it was given.
///
/// The reason for `None` is left out on purpose. An error of `reqwest` can
/// quote the whole address with its password.
pub(super) fn from_address(address: &Secret) -> Option<reqwest::Proxy> {
    let address = address.expose_secret();
    let parse = |address: &str| {
        let url = reqwest::Url::parse(address).ok()?;
        url.has_host().then_some(url)
    };
    let url = match parse(address) {
        // As in a variable, an address without a scheme is one of an HTTP
        // proxy. `proxy.example:3128` alone parses as a URL with the scheme
        // `proxy.example` and no host.
        None if !address.contains("://") => parse(&format!("http://{address}")),
        url => url,
    }
    .filter(|url| is_readable(url.as_str()))?;
    if let Some((_, place)) = address.rsplit_once('@') {
        let place = parse(&format!("{}://{place}", url.scheme()))?;
        if (place.host_str(), place.port()) != (url.host_str(), url.port()) {
            return None;
        }
    }
    reqwest::Proxy::all(url).ok()
}

/// Whether the matcher gets the proxy that `value` names.
///
/// A user name and a password must have `@`, `/`, `?` and `#` percent-encoded.
/// If one stands there as it is, the matcher takes a part of them into the
/// proxy's address (#1504). Then `reqwest` would write that part to the log, and
/// could look for it as a host. So the address that the matcher found must be
/// the whole one after the last `@`.
fn is_readable(value: &str) -> bool {
    let matcher = Matcher::builder().http(value).build();
    let Some(proxy) = matcher.intercept(&Uri::from_static("http://localhost/")) else {
        return false;
    };
    let Some((_, address)) = value.rsplit_once('@') else {
        return true;
    };
    let found = proxy.uri().authority().map_or("", Authority::as_str);
    address
        .strip_prefix(found)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
}

/// A connector layer that refuses every connection with `error`, before it
/// looks up a name or opens a socket. It covers a clone of the `reqwest`
/// client and a followed redirect too.
pub(super) fn refuse<R>(
    error: ProxyVariableError,
) -> FilterLayer<impl FnMut(R) -> Result<R, ProxyVariableError> + Clone + Send + Sync + 'static> {
    FilterLayer::new(move |_connection| Err(error.clone()))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    const GOOD: &str = "http://user:synthetic-password@proxy.example:3128";
    const BAD: &str = "socks9://user:synthetic-password@proxy.example:3128";

    /// The names in the error for these variables, which must hold no value.
    fn refused(variables: &[(&str, &str)]) -> Vec<&'static str> {
        names(check(|name| {
            variables
                .iter()
                .find(|(set, _)| *set == name)
                .map(|(_, value)| (*value).to_owned())
                .ok_or(VarError::NotPresent)
        }))
    }

    fn names(checked: Result<(), ProxyVariableError>) -> Vec<&'static str> {
        let Err(error) = checked else {
            return Vec::new();
        };
        let shown = format!("{error} {error:?}");
        // No assertion here prints the text, which could hold the value.
        assert!(!shown.contains("synthetic"), "the error shows a value");
        assert!(!shown.contains("proxy.example"), "the error shows a value");
        assert!(error.names.iter().all(|name| shown.contains(name)));
        error.names
    }

    #[test]
    fn a_value_that_the_client_would_drop_is_refused() {
        for value in [
            BAD,
            "ftp://proxy.example",
            "http://[bad",
            "http://proxy.example:3128 ",
            "http://proxy example",
            "http://",
            "/proxy.example",
            "*",
            " ",
            // A password with a character that must be percent-encoded.
            "http://user:synthetic@password@proxy.example:3128",
            "http://user:synthetic/password@proxy.example:3128",
            "http://user:synthetic?password@proxy.example:3128",
            "http://user:synthetic#password@proxy.example:3128",
            "http://user:1/synthetic@proxy.example:3128",
            "http://proxy/synthetic@proxy.example:3128",
            "socks5h://user:synthetic@password@proxy.example:1080",
        ] {
            assert_eq!(refused(&[("HTTPS_PROXY", value)]), ["HTTPS_PROXY"]);
        }
        for (case, value) in [
            "",
            GOOD,
            "https://proxy.example",
            "proxy.example",
            "proxy.example:3128",
            "http://user:synthetic%40password@proxy.example/path?query",
            "http://user@proxy.example",
            "socks4://proxy.example:1080",
            "socks4a://proxy.example:1080",
            "socks5://proxy.example:1080",
            "socks5h://user:synthetic-password@proxy.example:1080",
            "HTTP://proxy.example/path",
            "http://[::1]:3128",
        ]
        .into_iter()
        .enumerate()
        {
            // The number of the case stands for the value, which no failure
            // shows.
            let refused = refused(&[("HTTPS_PROXY", value)]);
            assert!(refused.is_empty(), "case {case}");
        }
    }

    #[test]
    fn only_a_variable_that_counts_is_refused() {
        type Case = (
            &'static [(&'static str, &'static str)],
            &'static [&'static str],
        );
        let cases: &[Case] = &[
            (&[], &[]),
            (&[("https_proxy", BAD)], &["https_proxy"]),
            (&[("HTTP_PROXY", BAD)], &["HTTP_PROXY"]),
            (&[("http_proxy", BAD)], &["http_proxy"]),
            (&[("ALL_PROXY", BAD)], &["ALL_PROXY"]),
            (&[("all_proxy", BAD)], &["all_proxy"]),
            // The upper-case spelling wins, also when it is empty.
            (&[("HTTPS_PROXY", GOOD), ("https_proxy", BAD)], &[]),
            (&[("HTTPS_PROXY", ""), ("https_proxy", BAD)], &[]),
            (
                &[("HTTPS_PROXY", BAD), ("https_proxy", GOOD)],
                &["HTTPS_PROXY"],
            ),
            // ALL_PROXY serves the scheme that has no address of its own.
            (&[("HTTPS_PROXY", GOOD), ("ALL_PROXY", BAD)], &["ALL_PROXY"]),
            (
                &[
                    ("HTTPS_PROXY", GOOD),
                    ("HTTP_PROXY", GOOD),
                    ("ALL_PROXY", BAD),
                ],
                &[],
            ),
            (
                &[("HTTPS_PROXY", BAD), ("ALL_PROXY", GOOD)],
                &["HTTPS_PROXY"],
            ),
            (
                &[
                    ("HTTPS_PROXY", BAD),
                    ("HTTP_PROXY", BAD),
                    ("ALL_PROXY", BAD),
                ],
                &["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"],
            ),
            // The client uses no variable in a CGI process.
            (&[("REQUEST_METHOD", "GET"), ("HTTPS_PROXY", BAD)], &[]),
        ];
        for (variables, expected) in cases {
            assert_eq!(refused(variables), *expected);
        }
    }

    #[test]
    fn a_value_that_is_not_utf_8_is_refused_and_the_next_spelling_counts() {
        let not_utf8 = || Err(VarError::NotUnicode(OsString::from("synthetic")));
        let checked = |lower: &str| {
            names(check(|name| match name {
                "HTTPS_PROXY" => not_utf8(),
                "https_proxy" => Ok(lower.to_owned()),
                _ => Err(VarError::NotPresent),
            }))
        };
        assert_eq!(checked(GOOD), ["HTTPS_PROXY"]);
        assert_eq!(checked(BAD), ["HTTPS_PROXY", "https_proxy"]);
    }

    #[test]
    fn the_message_names_each_variable_and_says_what_to_do() {
        let error = |names: &[&'static str]| {
            ProxyVariableError {
                names: names.to_vec(),
            }
            .to_string()
        };
        assert_eq!(
            error(&["HTTPS_PROXY"]),
            "cannot read a proxy address in `HTTPS_PROXY`; \
             correct the value or unset the variable"
        );
        assert_eq!(
            error(&["HTTPS_PROXY", "all_proxy"]),
            "cannot read a proxy address in `HTTPS_PROXY` or `all_proxy`; \
             correct the value or unset the variable"
        );
    }

    /// `tests/proxy_address.rs` has the addresses that are refused.
    #[test]
    fn an_address_in_the_configuration_is_read_as_a_url() {
        for (case, address) in [
            GOOD,
            "proxy.example",
            "proxy.example:3128",
            "user:synthetic-password@proxy.example:3128",
            "127.0.0.1:3128",
            "[::1]:3128",
            "HTTPS://proxy.example/path?query#fragment",
            "http://user@proxy.example:80",
            "http://:@proxy.example:3128",
            "http://user:synthetic-password@proxy.example:3128/a/../b",
            "socks5h://user:synthetic-password@proxy.example/..",
            " user:synthetic-password@proxy.example:3128\n",
            "socks4://proxy.example",
            "socks5h://user:synthetic-password@proxy.example",
            // The URL has these percent-encoded.
            "http://user:synthetic@password@proxy.example",
            "socks5://user:synthetic@password@proxy.example",
            "http://user:synthetic pässword@proxy.example",
            "http://user:100%@proxy.example",
        ]
        .into_iter()
        .enumerate()
        {
            // The number of the case stands for the address, which no failure
            // shows.
            assert!(from_address(&address.into()).is_some(), "case {case}");
        }
    }

    #[test]
    fn only_a_client_that_uses_the_environment_reads_it() {
        assert_eq!(ProxyConfig::Disabled.check(), Ok(()));
        let url = ProxyConfig::Url("http://127.0.0.1:9".into());
        assert_eq!(url.check(), Ok(()));
    }
}

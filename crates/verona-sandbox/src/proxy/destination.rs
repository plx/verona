//! Exact host names and pinned public HTTPS destinations for the shell proxy (#239).

use std::net::{IpAddr, SocketAddr};

use hyper::StatusCode;
use reqwest::{Client, Url};

use super::Proxy;

pub(crate) fn valid_domain(name: &str) -> bool {
    name.len() <= 253
        && name
            .rsplit_once('.')
            .is_some_and(|(_, last)| last.bytes().any(|b| b.is_ascii_lowercase()))
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && Url::parse(&format!("https://{name}/")).is_ok_and(|url| url.domain() == Some(name))
}

// Use a conservative subset of global unicast. Exclude whole special-purpose
// blocks, including individually routable exceptions, IPv6 transition prefixes
// and documentation space. See the IANA IPv4 and IPv6 special registries.
// std::net::IpAddr::is_global is unstable on the workspace MSRV.
fn public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => !matches!(
            v4.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 31, 196, _]
                | [192, 52, 193, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [192, 175, 48, _]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(v6) => {
            let [a, b, c, ..] = v6.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b, c),
                    (0x2001, 0..=0x1ff | 0xdb8, _)
                        | (0x2002, _, _)
                        | (0x2620, 0x4f, 0x8000)
                        | (0x3fff, 0..=0xfff, _)
                )
        }
    }
}

fn checked(addrs: Vec<SocketAddr>) -> Result<Vec<SocketAddr>, StatusCode> {
    if addrs.is_empty() || addrs.iter().any(|a| a.port() != 443 || !public(a.ip())) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(addrs)
}

impl Proxy {
    async fn addresses(&self) -> Result<Vec<SocketAddr>, StatusCode> {
        #[cfg(test)]
        if let Some(local) = self.fixture {
            assert!(local.ip().is_loopback());
            return Ok(vec![local]);
        }
        // Absolute DNS lookup. The exact same addresses go into the client,
        // so a second lookup cannot select a different destination.
        let host = format!("{}.", self.domain);
        #[expect(
            clippy::map_err_ignore,
            reason = "the sandboxed command gets only a status, and the resolver's error can tell it about the host's network"
        )]
        let addresses = tokio::net::lookup_host((host.as_str(), 443))
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        checked(addresses.collect())
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the sandbox egress client forwards a sandboxed command's own request, not one Verona makes: it pins the checked public addresses with resolve_to_addrs, bypasses proxies and makes a single attempt with no redirects, which HttpClient's policy cannot express"
    )]
    pub(super) async fn destination(&self, uri: &hyper::Uri) -> Result<(Client, Url), StatusCode> {
        #[expect(
            clippy::map_err_ignore,
            reason = "valid_domain has parsed this same URL, so this cannot fail"
        )]
        let mut url =
            Url::parse(&format!("https://{}/", self.domain)).map_err(|_| StatusCode::FORBIDDEN)?;
        // The request contributes only path and query, never an authority.
        url.set_path(uri.path());
        url.set_query(uri.query());
        #[cfg(test)]
        if let Some(local) = self.fixture {
            url.set_scheme("http").unwrap();
            url.set_port(Some(local.port())).unwrap();
        }
        let addresses = self.addresses().await?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the sandboxed command gets only a status, and a client that cannot be built is a fault of the host"
        )]
        let client = Client::builder()
            .no_proxy()
            .https_only(url.scheme() == "https")
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .resolve_to_addrs(&self.domain, &addresses)
            .timeout(std::time::Duration::from_secs(8))
            .build()
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        Ok((client, url))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_is_all_or_nothing() {
        let valid: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let v6 = "[2606:2800:220:1:248:1893:25c8:1946]:443".parse().unwrap();
        assert_eq!(checked(vec![valid, v6]).unwrap(), [valid, v6]);
        assert!(checked(vec![]).is_err());
        for blocked in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.31.0.1",
            "192.168.1.1",
            "192.0.2.1",
            "198.18.0.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "2001:db8::1",
            "2002:7f00:1::",
            "3fff::42",
            "ff02::1",
        ] {
            let addr = SocketAddr::new(blocked.parse().unwrap(), 443);
            assert!(checked(vec![valid, addr]).is_err(), "{addr}");
        }
        assert!(checked(vec![SocketAddr::new(valid.ip(), 80)]).is_err());
    }
}

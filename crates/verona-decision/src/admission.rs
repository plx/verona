//! Loopback checks for the reservation each backend sends to the HTTP client (#1008).

use std::num::NonZeroU32;
use std::time::Duration;

use reqwest::{StatusCode, Url, header::HeaderMap};
use verona_provider::{
    adapter::Credentials,
    http::{HttpClient, HttpConfig, ProxyConfig},
    ratelimit::{Limits, QuotaScope, RateLimitKey, RateLimits, TokenBudget},
};
use verona_types::secret::Secret;
use verona_types::time::Timestamp;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

/// Probe input and total capacity independently. Only the exact reservation
/// can reach the mock on the last try while both earlier tries stay local.
pub(super) async fn check(
    quota: &QuotaScope,
    key: Option<&str>,
    output: u32,
    send: impl AsyncFn(&MockServer, HttpClient, Vec<u8>),
) {
    // Ten UTF-8 bytes, nine characters. Admission rounds up to four tokens.
    let body = r#"{"x":"é"}"#.as_bytes();
    let total = 4 + output;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let origin = Url::parse(&server.uri()).unwrap();
    let credentials = key.map_or(Credentials::None, |s| Credentials::ApiKey(Secret::new(s)));
    for (capacity, input, admitted) in [(total - 1, 4, false), (total, 3, false), (total, 4, true)]
    {
        let limits = RateLimits::new(
            Limits {
                requests: None,
                tokens: NonZeroU32::new(capacity),
            },
            Duration::ZERO,
        );
        // A previous response taught this queue its separate input ceiling.
        let probe = limits
            .acquire(
                RateLimitKey::new(quota.clone(), &origin, &credentials),
                TokenBudget {
                    input: 0,
                    output: 0,
                },
            )
            .await
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("anthropic-ratelimit-input-tokens-limit", input.into());
        probe.observe(StatusCode::OK, &headers, Timestamp::from_millis(0));
        let http = HttpClient::single_request(HttpConfig {
            proxy: ProxyConfig::Disabled,
            ..HttpConfig::default()
        })
        .unwrap()
        .with_rate_limits(limits);
        send(&server, http, body.to_vec()).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            usize::from(admitted),
            "{quota} with {input} input and {capacity} total"
        );
        if admitted {
            assert_eq!(requests[0].body, body);
        }
    }
}

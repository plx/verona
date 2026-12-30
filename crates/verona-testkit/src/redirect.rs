//! Checks that a client follows no redirect. Owned by #1300.
//!
//! A redirect names the next host, so a client that follows it can hand that
//! host its key and the conversation. [`refused`] checks one call, and
//! [`refused_by_adapter`] a provider adapter's model call.

use std::error::Error;
use std::fmt::Debug;

use futures::StreamExt;
use http::StatusCode;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use verona_provider::adapter::{Credentials, ProviderAdapter};
use verona_provider::error::ProviderError;
use verona_provider::request::CanonicalRequest;
use verona_types::error::ErrorChain;
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The redirects that send a client to another host: 302 as a `GET`, 307 and
/// 308 with the same method and body.
pub const REDIRECTS: [StatusCode; 3] = [
    StatusCode::FOUND,
    StatusCode::TEMPORARY_REDIRECT,
    StatusCode::PERMANENT_REDIRECT,
];

/// The secret in the query of each redirect's target. [`refused`] looks for it
/// in the error, and a caller can look for it in a log.
pub const TARGET_SECRET: &str = "redirect-target-secret";

/// Runs `call` once for each of [`REDIRECTS`], with the address of a server
/// that redirects every request to a second server, and returns each status
/// with the error that `call` gave for it.
///
/// The redirect also asks for a retry, in its headers and with the error codes
/// for a rate limit, and its body quotes the target.
///
/// # Panics
///
/// If the second server gets any request, the first gets more than one or
/// none, `call` succeeds, or its error shows the target's query.
#[expect(
    clippy::expect_used,
    reason = "wiremock records requests unless a server is built without recording"
)]
pub async fn refused<T: Debug, E: Error>(
    call: impl AsyncFn(String) -> Result<T, E>,
) -> Vec<(StatusCode, E)> {
    let mut errors = Vec::new();
    for status in REDIRECTS {
        let first = MockServer::start().await;
        let second = MockServer::start().await;
        let target = format!("{}/moved?key={TARGET_SECRET}", second.uri());
        let redirect = ResponseTemplate::new(status.as_u16())
            .insert_header("location", target.as_str())
            .insert_header("x-should-retry", "true")
            .insert_header("retry-after", "0")
            .set_body_json(json!({"error": {
                "type": "rate_limit_error",
                "code": "rate_limit_exceeded",
                "message": format!("moved to {target}"),
            }}));
        Mock::given(any())
            .respond_with(redirect)
            .mount(&first)
            .await;

        let result = call(first.uri()).await;
        let received = |requests: Option<Vec<_>>| requests.expect("requests are recorded").len();
        let followed = received(second.received_requests().await);
        assert_eq!(followed, 0, "{status}: the second server got a request");
        let sent = received(first.received_requests().await);
        assert_eq!(sent, 1, "{status}: the first server got {sent} requests");
        let error = match result {
            #[expect(
                clippy::panic,
                reason = "a call that succeeds must fail the test, as the documentation says"
            )]
            Ok(value) => panic!("{status}: the call succeeded with {value:?}"),
            Err(error) => error,
        };
        let shown = format!("{} {error:?}", ErrorChain::new(&error));
        assert!(!shown.contains(TARGET_SECRET), "{status}: {shown}");
        errors.push((status, error));
    }
    errors
}

/// Checks with [`refused`] that the adapter `build` makes for a base URL sends
/// `request` once and ends with one [`ProviderError::InvalidRequest`], which
/// is not retried, naming the status.
///
/// # Panics
///
/// If it does not, or if the adapter cannot lower `request`.
#[expect(
    clippy::expect_used,
    reason = "the caller passes a request that its adapter can lower"
)]
pub async fn refused_by_adapter<A: ProviderAdapter>(
    build: impl Fn(&str) -> A + Send + Sync,
    request: &CanonicalRequest,
    credentials: &Credentials,
) {
    let errors = refused(async |base: String| {
        let adapter = build(&base);
        let lowered = adapter.lower(request).expect("the request lowers");
        let mut events = adapter.stream(lowered, credentials.clone(), CancellationToken::new());
        match events.next().await {
            Some(Err(error)) => {
                assert!(events.next().await.is_none(), "an event after {error}");
                Err(error)
            }
            other => Ok(other),
        }
    })
    .await;
    for (status, error) in errors {
        #[expect(
            clippy::panic,
            reason = "another error must fail the test, as the documentation says"
        )]
        let ProviderError::InvalidRequest(detail) = &error else {
            panic!("{status}: {error:?}");
        };
        assert_eq!(detail.status, Some(status.as_u16()));
        assert!(!error.is_retryable(), "{status}: {error:?}");
        assert!(error.to_string().contains(status.as_str()), "{error}");
    }
}

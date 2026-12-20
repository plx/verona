//! Reviewed metadata projections before any logging sink (#1061).
#![cfg(test)]

#[path = "metadata/labels.rs"]
mod labels;
#[path = "metadata/vocabulary.rs"]
mod vocabulary;

#[path = "support/observer.rs"]
mod observer;

use std::collections::BTreeMap;

use observer::{Capture, Datum, Datum::Text};
use tracing_subscriber::layer::SubscriberExt;
use verona_log::{self as vl, Context, render};
use verona_types::secret::REDACTED;

fn observed(emit: impl FnOnce()) -> BTreeMap<&'static str, Datum> {
    let capture = Capture::default();
    tracing::subscriber::with_default(tracing_subscriber::registry().with(capture.clone()), emit);
    let [event] = capture.take();
    event.fields
}

#[cfg(feature = "http")]
mod protocol {
    use http::{HeaderMap, Method, Request, Response, StatusCode, Uri, Version};

    use super::{BTreeMap, Context, Datum, REDACTED, Text, observed, render, vl};

    #[test]
    fn numeric_status_survives_message_formatting_and_scoped_delivery() {
        let status = StatusCode::UNAUTHORIZED;
        assert_eq!(render(&Context::strict(), &status), "401");
        let custom = StatusCode::from_u16(599).unwrap();
        let extension = Method::from_bytes(b"X-CUSTOMER-SENTINEL").unwrap();
        let fields = observed(|| {
            vl::info!("status {code} ({code:04X})", code = status;
                status, custom, hidden = sensitive!(status), extension,
                method = Method::QUERY, version = Version::HTTP_2);
        });
        assert_eq!(
            fields,
            BTreeMap::from([
                ("message", Text("status 401 (0191)".to_owned())),
                ("status", Datum::U64(401)),
                ("custom", Datum::U64(599)),
                ("hidden", Text(REDACTED.to_owned())),
                ("extension", Text(REDACTED.to_owned())),
                ("method", Text("QUERY".to_owned())),
                ("version", Text("HTTP/2.0".to_owned())),
            ])
        );
    }

    #[test]
    fn versions_and_exact_standard_methods_are_public() {
        let strict = Context::strict();
        for (version, expected) in [
            (Version::HTTP_09, "HTTP/0.9"),
            (Version::HTTP_10, "HTTP/1.0"),
            (Version::HTTP_11, "HTTP/1.1"),
            (Version::HTTP_2, "HTTP/2.0"),
            (Version::HTTP_3, "HTTP/3.0"),
        ] {
            assert_eq!(render(&strict, &version), expected);
        }
        for name in [
            "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH", "QUERY",
        ] {
            let method = Method::from_bytes(name.as_bytes()).unwrap();
            assert_eq!(render(&strict, &method), name);
            assert_eq!(vl::render_as!(strict, private!(method)), REDACTED);
        }
    }

    #[test]
    fn a_public_method_does_not_promote_its_extension_text() {
        let strict = Context::strict();
        for name in ["get", "X-CUSTOMER", "GET-CUSTOMER-SENTINEL"] {
            let method = Method::from_bytes(name.as_bytes()).unwrap();
            assert_eq!(render(&strict, &method), REDACTED);
            assert_eq!(vl::render_as!(strict, public!(method)), REDACTED);
            #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
            {
                let dev = vl::TestContext::development();
                assert_eq!(render(&dev, &method), format!("\"{name}\""));
                assert_eq!(vl::render_as!(dev, sensitive!(method)), REDACTED);
            }
        }
    }

    #[test]
    fn builder_errors_reveal_only_a_closed_category() {
        let method = Request::builder().method("BAD METHOD");
        let status = Response::builder().status(42);
        let uri = Request::builder().uri("bad path");
        let name = Request::builder().header("bad name", "value");
        let value = Request::builder().header("authorization", "sentinel\n");
        let mut parts = http::uri::Parts::default();
        parts.scheme = Some(http::uri::Scheme::HTTPS);
        let invalid_parts = Uri::from_parts(parts).unwrap_err();
        let full = HeaderMap::<()>::try_with_capacity(usize::MAX).unwrap_err();
        for (error, expected) in [
            (method.body(()).unwrap_err(), "invalid_method"),
            (status.body(()).unwrap_err(), "invalid_status"),
            (uri.body(()).unwrap_err(), "invalid_uri"),
            (invalid_parts.into(), "invalid_uri"),
            (name.body(()).unwrap_err(), "invalid_header_name"),
            (value.body(()).unwrap_err(), "invalid_header_value"),
            (full.into(), "too_many_headers"),
        ] {
            assert_eq!(render(&Context::strict(), &error), expected);
        }
    }
}

#[cfg(feature = "uuid")]
#[test]
fn uuid_placeholder_is_fixed_even_for_nil_or_with_a_key() {
    use uuid::Uuid;

    let nil = Uuid::nil();
    let id = Uuid::try_parse("12345678-1234-7ABC-ABCD-1234567890AB").unwrap();
    let canonical = "12345678-1234-7abc-abcd-1234567890ab";
    let strict = Context::strict();
    assert_eq!(render(&strict, &id), "<uuid>");
    assert_eq!(vl::render_as!(strict, fallback!(id, mask)), REDACTED);
    assert_eq!(
        vl::render_as!(strict, public!(id, "Synthetic fixture ID")),
        canonical
    );
    #[cfg(feature = "test-support")]
    assert_eq!(
        render(&vl::TestContext::strict_with_key([7; 32]), &[nil, id]),
        "[<uuid>, <uuid>]"
    );
    #[cfg(all(debug_assertions, feature = "dev-disclosure", feature = "test-support"))]
    assert_eq!(render(&vl::TestContext::development(), &id), canonical);

    let fields = observed(|| {
        vl::info!("id {first}", first = id; nil, id, hidden = sensitive!(id));
    });
    assert_eq!(
        fields,
        BTreeMap::from([
            ("message", Text("id <uuid>".to_owned())),
            ("nil", Text("<uuid>".to_owned())),
            ("id", Text("<uuid>".to_owned())),
            ("hidden", Text(REDACTED.to_owned())),
        ])
    );
}

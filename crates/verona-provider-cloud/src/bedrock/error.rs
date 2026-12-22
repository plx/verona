//! Classify SDK and service errors without rendering a signed request (#222).

use std::time::Duration;

use aws_sdk_bedrockruntime::{
    config::http::HttpResponse,
    error::{ProvideErrorMetadata, SdkError},
    operation::invoke_model_with_response_stream::InvokeModelWithResponseStreamError,
    types::error::ResponseStreamError,
};
use aws_smithy_types::event_stream::RawMessage;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use verona_provider::{
    error::{ErrorDetail, ProviderError},
    http::parse_retry_after,
};
use verona_provider_anthropic::error::is_prompt_too_long;
use verona_types::ProviderRequestId;
use verona_types::time::Timestamp;

/// Header in which some AWS services name a retry delay in milliseconds.
const AMZ_RETRY_AFTER_HEADER: &str = "x-amz-retry-after";

/// Classify a request that failed before its stream opened. A retry delay
/// that the response gives as a date is measured from `now`.
pub(super) fn opening(
    error: &SdkError<InvokeModelWithResponseStreamError>,
    now: Timestamp,
) -> ProviderError {
    let response = error.raw_response();
    let status = response.and_then(|r| StatusCode::from_u16(r.status().as_u16()).ok());
    let request_id = response
        .and_then(|r| r.headers().get("x-amzn-requestid"))
        .map(ProviderRequestId::from);
    let retry_after = response.and_then(|r| retry_after(r, now));
    classify(error, status, request_id, retry_after, None)
}

/// The delay that `response` asks for before a retry. AWS's own header wins,
/// read as the SDK reads it (`retry_after_from_ctx` in `aws-runtime`). A
/// value that does not parse counts as absent, as in [`parse_retry_after`].
fn retry_after(response: &HttpResponse, now: Timestamp) -> Option<Duration> {
    let headers = response.headers();
    if let Some(Ok(millis)) = headers.get(AMZ_RETRY_AFTER_HEADER).map(str::parse) {
        return Some(Duration::from_millis(millis));
    }
    // The SDK has its own header type. It holds only names and values that
    // `http` accepted, so this conversion skips nothing.
    let headers: HeaderMap = headers
        .iter_bytes()
        .filter_map(|(name, value)| {
            let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
            Some((name, HeaderValue::from_bytes(value).ok()?))
        })
        .collect();
    parse_retry_after(&headers, now)
}

pub(super) fn reading(
    error: &SdkError<ResponseStreamError, RawMessage>,
    request_id: Option<ProviderRequestId>,
) -> ProviderError {
    // The event-stream exception header determines the typed variant. The
    // service payload may contain only a message with no error code.
    let kind = error.as_service_error().and_then(|service| match service {
        ResponseStreamError::ThrottlingException(_) => Some("ThrottlingException"),
        ResponseStreamError::ModelTimeoutException(_) => Some("ModelTimeoutException"),
        ResponseStreamError::ValidationException(_) => Some("ValidationException"),
        ResponseStreamError::ServiceUnavailableException(_) => Some("ServiceUnavailableException"),
        ResponseStreamError::ModelStreamErrorException(_) => Some("ModelStreamErrorException"),
        ResponseStreamError::InternalServerException(_) => Some("InternalServerException"),
        _ => None,
    });
    classify(error, None, request_id, None, kind)
}

/// Classify by the documented exception names, then by the shared default for
/// the status. See the [parent docs](super#errors).
fn classify<E: ProvideErrorMetadata, R>(
    error: &SdkError<E, R>,
    status: Option<StatusCode>,
    request_id: Option<ProviderRequestId>,
    retry_after: Option<Duration>,
    kind: Option<&str>,
) -> ProviderError {
    // SDK diagnostics can include request headers, model inputs and
    // credentials. Only classify service codes and known failure categories.
    let service = error.as_service_error();
    let code = kind
        .or_else(|| service.and_then(ProvideErrorMetadata::code))
        .unwrap_or_default();
    let is = |name: &str| code.eq_ignore_ascii_case(name);
    let detail = ErrorDetail {
        message: "Bedrock inference failed".into(),
        code: (!code.is_empty()).then(|| code.to_owned()),
        request_id,
        status: status.map(|status| status.as_u16()),
    };
    // AWS documents no `x-should-retry` header.
    let should_retry = None;
    if is("AccessDeniedException")
        || is("UnrecognizedClientException")
        || is("ExpiredTokenException")
        || matches!(error, SdkError::ConstructionFailure(_))
    {
        ProviderError::Auth(detail)
    } else if is("ModelNotReadyException") || is("ServiceUnavailableException") {
        ProviderError::Overloaded {
            detail,
            retry_after,
            should_retry,
        }
    } else if is("ThrottlingException") || is("ServiceQuotaExceededException") {
        ProviderError::RateLimited {
            detail,
            retry_after,
            should_retry,
        }
    } else if matches!(
        error,
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_)
    ) || is("ModelTimeoutException")
    {
        ProviderError::Network {
            detail,
            should_retry,
        }
    } else if is("ValidationException") {
        if service
            .and_then(ProvideErrorMetadata::message)
            .is_some_and(is_prompt_too_long)
        {
            ProviderError::ContextTooLong(detail)
        } else {
            ProviderError::InvalidRequest(detail)
        }
    } else if is("ModelErrorException") || is("ModelStreamErrorException") {
        ProviderError::Server {
            detail,
            should_retry,
        }
    } else if let Some(status) = status.filter(|status| !status.is_success()) {
        ProviderError::from_status(status, detail, retry_after, should_retry)
    } else {
        // A stream event, or a response that succeeded but was not readable.
        ProviderError::Server {
            detail,
            should_retry,
        }
    }
}

pub(super) fn malformed(request_id: Option<&ProviderRequestId>) -> ProviderError {
    ProviderError::malformed_stream("invalid Bedrock stream event", request_id.cloned())
}

#[cfg(test)]
mod tests {
    use aws_sdk_bedrockruntime::error::ErrorMetadata;
    use aws_smithy_types::body::SdkBody;

    use super::*;

    type OpenError = InvokeModelWithResponseStreamError;

    /// Thirty seconds before [`DATE`].
    const NOW: Timestamp = Timestamp::from_unix_secs(784_111_747);
    const DATE: &str = "Sun, 06 Nov 1994 08:49:37 GMT";

    fn response(status: u16, headers: &[(&'static str, &'static str)]) -> HttpResponse {
        let mut response = HttpResponse::new(status.try_into().unwrap(), SdkBody::empty());
        response.headers_mut().insert("x-amzn-requestid", "req-1");
        for (name, value) in headers {
            response.headers_mut().insert(*name, *value);
        }
        response
    }

    /// A service error with `code`, or one that names no exception.
    fn service(status: u16, code: Option<&str>) -> ProviderError {
        service_with(status, code, &[("retry-after", "7")])
    }

    fn service_with(
        status: u16,
        code: Option<&str>,
        headers: &[(&'static str, &'static str)],
    ) -> ProviderError {
        let mut meta = ErrorMetadata::builder();
        if let Some(code) = code {
            meta = meta.code(code);
        }
        let error = OpenError::generic(meta.build());
        opening(
            &SdkError::service_error(error, response(status, headers)),
            NOW,
        )
    }

    #[test]
    fn a_retry_delay_is_read_in_every_documented_form() {
        const AMZ: &str = "x-amz-retry-after";
        const MS: &str = "retry-after-ms";
        const HTTP: &str = "retry-after";
        let secs = Duration::from_secs;
        let millis = Duration::from_millis;
        for (headers, expected) in [
            (&[][..], None),
            (&[(HTTP, "7")], Some(secs(7))),
            (&[(HTTP, DATE)], Some(secs(30))),
            (&[(HTTP, "soon")], None),
            (&[(MS, "250"), (HTTP, "7")], Some(millis(250))),
            (&[(AMZ, "1500")], Some(millis(1_500))),
            // The caller's retry policy, not the adapter, limits the delay.
            (&[(AMZ, "3600000")], Some(secs(3_600))),
            // AWS's header wins over every other one.
            (&[(AMZ, "1500"), (HTTP, "7")], Some(millis(1_500))),
            (&[(AMZ, "1500"), (HTTP, DATE)], Some(millis(1_500))),
            (&[(AMZ, "1500"), (MS, "250")], Some(millis(1_500))),
            // One that is not a whole number is ignored, as in the SDK.
            (&[(AMZ, "soon")], None),
            (&[(AMZ, "soon"), (HTTP, "7")], Some(secs(7))),
            (&[(AMZ, "-1"), (HTTP, DATE)], Some(secs(30))),
            (&[(AMZ, "1.5"), (MS, "250")], Some(millis(250))),
        ] {
            for (status, code, kind) in [
                (429, Some("ThrottlingException"), "rate_limited"),
                (503, Some("ServiceUnavailableException"), "overloaded"),
                (529, None, "overloaded"),
            ] {
                let error = service_with(status, code, headers);
                assert_eq!(error.kind(), kind);
                assert_eq!(error.retry_after(), expected, "{status} {headers:?}");
            }
        }
    }

    #[test]
    fn an_unnamed_failure_takes_the_shared_default_for_its_status() {
        for status in 300..=599 {
            for code in [None, Some("FutureException")] {
                let error = service(status, code);
                let detail = error.detail().unwrap().clone();
                assert_eq!(detail.status, Some(status));
                assert_eq!(detail.code.as_deref(), code);
                assert_eq!(detail.request_id, Some("req-1".into()));
                let expected = ProviderError::from_status(
                    StatusCode::from_u16(status).unwrap(),
                    detail,
                    Some(Duration::from_secs(7)),
                    None,
                );
                assert_eq!(error, expected, "{status} {code:?}");
            }
        }
    }

    #[test]
    fn a_documented_exception_wins_over_its_status() {
        for (status, code, kind) in [
            (400, "ServiceQuotaExceededException", "rate_limited"),
            (400, "ExpiredTokenException", "auth"),
            (408, "ModelTimeoutException", "network"),
            (424, "ModelErrorException", "server"),
            (424, "ModelStreamErrorException", "server"),
            (429, "ModelNotReadyException", "overloaded"),
        ] {
            assert_eq!(service(status, Some(code)).kind(), kind, "{code}");
        }
    }

    #[test]
    fn an_unreadable_success_is_a_server_error() {
        let error = opening(
            &SdkError::response_error("truncated", response(200, &[])),
            NOW,
        );
        assert_eq!(error.kind(), "server");
        let detail = error.detail().unwrap();
        assert_eq!(detail.status, Some(200));
        assert_eq!(detail.request_id, Some("req-1".into()));
    }
}

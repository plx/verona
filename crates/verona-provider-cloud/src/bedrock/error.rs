//! Classify SDK and service errors without rendering a signed request (#222).

use std::time::Duration;

use aws_sdk_bedrockruntime::{
    error::{ProvideErrorMetadata, SdkError},
    operation::invoke_model_with_response_stream::InvokeModelWithResponseStreamError,
    types::error::ResponseStreamError,
};
use aws_smithy_types::event_stream::RawMessage;
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_provider_anthropic::error::is_prompt_too_long;

pub(super) fn opening(error: &SdkError<InvokeModelWithResponseStreamError>) -> ProviderError {
    let response = error.raw_response();
    let status = response.map(|r| r.status().as_u16());
    let header = |key: &str| response.and_then(|r| r.headers().get(key));
    let request_id = header("x-amzn-requestid").map(str::to_owned);
    let retry_after = header("retry-after")
        .and_then(|value| value.parse().ok())
        .map(Duration::from_secs);
    classify(error, status, request_id, retry_after, None)
}

pub(super) fn reading(
    error: &SdkError<ResponseStreamError, RawMessage>,
    request_id: Option<String>,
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

fn classify<E: ProvideErrorMetadata, R>(
    error: &SdkError<E, R>,
    status: Option<u16>,
    request_id: Option<String>,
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
        status,
    };
    if matches!(status, Some(401 | 403))
        || is("AccessDeniedException")
        || is("UnrecognizedClientException")
        || is("ExpiredTokenException")
        || matches!(error, SdkError::ConstructionFailure(_))
    {
        ProviderError::Auth(detail)
    } else if is("ModelNotReadyException")
        || is("ServiceUnavailableException")
        || status == Some(503)
    {
        ProviderError::Overloaded {
            detail,
            retry_after,
        }
    } else if status == Some(429)
        || is("ThrottlingException")
        || is("ServiceQuotaExceededException")
    {
        ProviderError::RateLimited {
            detail,
            retry_after,
        }
    } else if matches!(
        error,
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_)
    ) || is("ModelTimeoutException")
    {
        ProviderError::Network(detail)
    } else if is("ValidationException")
        && service
            .and_then(ProvideErrorMetadata::message)
            .is_some_and(is_prompt_too_long)
    {
        ProviderError::ContextTooLong(detail)
    } else if matches!(status, Some(400 | 404 | 413)) || is("ValidationException") {
        ProviderError::InvalidRequest(detail)
    } else {
        ProviderError::Server(detail)
    }
}

pub(super) fn malformed() -> ProviderError {
    ProviderError::Server(ErrorDetail::new("invalid Bedrock stream event"))
}

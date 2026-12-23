//! The HTTP client that keeps a server's URL out of transport errors (#1298).
//!
//! A service can take its token in the path or the query of its URL, so an
//! error names only the scheme, host and port. The SDK logs some errors
//! before it returns them. [`Client`] therefore rewrites an error before the
//! SDK sees it, for every request and for both kinds of HTTP endpoint.

use std::{borrow::Cow, collections::HashMap, sync::Arc};

use futures::stream::BoxStream;
use http::{HeaderName, HeaderValue};
use rmcp::{
    model::ClientJsonRpcMessage,
    transport::streamable_http_client::{
        AuthRequiredError, InsufficientScopeError, SseError, StreamableHttpClient,
        StreamableHttpError, StreamableHttpPostResponse, StreamableHttpResponseLimits,
    },
};
use sse_stream::Sse;
use url::Url;

type Headers = HashMap<HeaderName, HeaderValue>;
type Events = BoxStream<'static, Result<Sse, SseError>>;
pub(super) type Failure = StreamableHttpError<reqwest::Error>;

/// Stands in for a `WWW-Authenticate` header, which often holds the path.
const CHALLENGE: &str = "<challenge omitted>";

/// Sends requests through the wrapped client and rewrites its errors.
#[derive(Clone)]
pub(super) struct Client<C>(C);

impl<C> Client<C> {
    pub(super) const fn new(inner: C) -> Self {
        Self(inner)
    }
}

/// Leave out what an error can say about the URL past its port.
fn hide_url(error: Failure) -> Failure {
    match error {
        StreamableHttpError::Client(error) => {
            let origin = error
                .url()
                .and_then(|url| Url::parse(&url.origin().ascii_serialization()).ok());
            StreamableHttpError::Client(match origin {
                Some(origin) => error.with_url(origin),
                None => error.without_url(),
            })
        }
        // The SDK builds an owned text from the body of the response, which
        // can repeat the URL. `Client` keeps no body with an HTTP status, so
        // the other text here is about a body that is not JSON-RPC.
        StreamableHttpError::UnexpectedServerResponse(Cow::Owned(text)) => {
            let status = text
                .strip_suffix(": ")
                .filter(|status| status.starts_with("HTTP "));
            StreamableHttpError::UnexpectedServerResponse(match status {
                Some(status) => status.to_owned().into(),
                None => "the body is not a JSON-RPC message".into(),
            })
        }
        StreamableHttpError::AuthRequired(_) => {
            StreamableHttpError::AuthRequired(AuthRequiredError::new(CHALLENGE.into()))
        }
        StreamableHttpError::InsufficientScope(error) => StreamableHttpError::InsufficientScope(
            InsufficientScopeError::new(CHALLENGE.into(), error.required_scope),
        ),
        // The other errors hold neither the URL nor the text of a body.
        other => other,
    }
}

impl<C> StreamableHttpClient for Client<C>
where
    C: StreamableHttpClient<Error = reqwest::Error> + Sync,
{
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: Headers,
    ) -> Result<StreamableHttpPostResponse, Failure> {
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            StreamableHttpResponseLimits::default(),
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: Headers,
        limit: usize,
    ) -> Result<StreamableHttpPostResponse, Failure> {
        let mut limits = StreamableHttpResponseLimits::default();
        limits.max_sse_event_size = limit;
        self.post_message_with_response_limits(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            limits,
        )
        .await
    }

    async fn post_message_with_response_limits(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: Headers,
        mut limits: StreamableHttpResponseLimits,
    ) -> Result<StreamableHttpPostResponse, Failure> {
        // An error page often repeats the path and the query. This limit
        // drops it and still reads a JSON-RPC error in full.
        limits.max_error_response_size = 0;
        self.0
            .post_message_with_response_limits(
                uri,
                message,
                session_id,
                auth_header,
                custom_headers,
                limits,
            )
            .await
            .map_err(hide_url)
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: Headers,
    ) -> Result<(), Failure> {
        self.0
            .delete_session(uri, session_id, auth_header, custom_headers)
            .await
            .map_err(hide_url)
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: Headers,
    ) -> Result<Events, Failure> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
            StreamableHttpResponseLimits::default().max_sse_event_size,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: Headers,
        limit: usize,
    ) -> Result<Events, Failure> {
        self.0
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_header,
                custom_headers,
                limit,
            )
            .await
            .map_err(hide_url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_challenge_keeps_its_scope_and_leaves_out_the_header() {
        let header = r#"Bearer scope="read", resource_metadata="https://docs.example/SENTINEL""#;
        let required = hide_url(StreamableHttpError::AuthRequired(AuthRequiredError::new(
            header.into(),
        )));
        let scope = hide_url(StreamableHttpError::InsufficientScope(
            InsufficientScopeError::new(header.into(), Some("read".into())),
        ));
        for error in [&required, &scope] {
            assert!(!format!("{error:?}").contains("SENTINEL"), "{error:?}");
        }
        assert!(matches!(required, StreamableHttpError::AuthRequired(_)));
        assert!(matches!(
            scope,
            StreamableHttpError::InsufficientScope(error)
                if error.get_required_scope() == Some("read")
        ));
    }
}

//! Host-supplied HTTP handlers using the native hook protocol (#277).

use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;
use verona_provider::http::{BodyError, HttpClient, HttpConfig, HttpError, ProxyConfig};
use verona_types::{
    HttpEndpoint,
    endpoint::{HookUrl, IntoEndpoint},
};

use crate::{FailurePolicy, Handler, HandlerError, HandlerKind, Outcome, Request, SetupError};

const MAX_REPLY_BYTES: usize = 64 * 1024;

/// A single POST to an explicit endpoint for each invocation. The JSON
/// body is the same [`Request`] recorded by the engine. A successful reply
/// must contain a single applicable [`Outcome`] of at most 64 KiB.
///
/// The client never retries, follows redirects or uses proxy settings from
/// the environment. A timeout cancels the local exchange. The remote server
/// may have received the event even when the run failed.
#[derive(Clone, Debug)]
pub struct HttpHook {
    client: HttpClient,
    endpoint: HttpEndpoint<HookUrl>,
    timeout: Duration,
    policy: FailurePolicy,
}

impl HttpHook {
    /// Use the given HTTP(S) endpoint and total exchange timeout. The
    /// failure policy affects only pre-tool failures in the engine.
    ///
    /// # Errors
    /// Rejects zero or unrepresentable timeouts, invalid URLs, URL
    /// credentials and fragments, and HTTP client configuration failures.
    pub fn new(
        endpoint: impl IntoEndpoint<HookUrl>,
        timeout: Duration,
        policy: FailurePolicy,
    ) -> Result<Self, SetupError> {
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err(SetupError::Timeout(HandlerKind::Http));
        }
        let endpoint = endpoint.into_endpoint().map_err(SetupError::Url)?;
        let client = HttpClient::single_request(HttpConfig {
            connect_timeout: timeout,
            first_byte_timeout: None,
            idle_timeout: None,
            proxy: ProxyConfig::Disabled,
            max_error_body_bytes: 0,
            ..HttpConfig::default()
        })
        .map_err(SetupError::Client)?;
        Ok(Self {
            client,
            endpoint,
            timeout,
            policy,
        })
    }

    async fn exchange(&self, request: &Request) -> Result<Outcome, HandlerError> {
        let post = self
            .client
            .post(self.endpoint.as_url().clone())
            .json(request);
        let response = self
            .client
            .send(post)
            .await
            .map_err(|error| match error.status() {
                Some(status) => HandlerError::Status(status.as_u16()),
                None => HandlerError::Request(without_url(error)),
            })?;
        let body = response
            .bytes_limited(MAX_REPLY_BYTES)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge { .. } => HandlerError::ReplyTooLarge,
                BodyError::Read(error) => HandlerError::ReadReply(without_url(error)),
            })?;
        let outcome: Outcome = serde_json::from_slice(&body)
            .map_err(|error| HandlerError::HttpReply((&error).into()))?;
        outcome.validate(request.event.point())?;
        Ok(outcome)
    }
}

/// `error` without the endpoint's URL, whose path or query can hold a token.
fn without_url(error: HttpError) -> HttpError {
    match error {
        HttpError::Config(error) => HttpError::Config(error.without_url()),
        HttpError::Request(error) => HttpError::Request(error.without_url()),
        HttpError::Connect(error) => HttpError::Connect(error.without_url()),
        HttpError::Transport { source, request_id } => HttpError::Transport {
            source: source.without_url(),
            request_id,
        },
        error @ (HttpError::Admission(_)
        | HttpError::Proxy(_)
        | HttpError::ProxyAddress
        | HttpError::FirstByteTimeout { .. }
        | HttpError::IdleTimeout { .. }
        | HttpError::Status(_)) => error,
    }
}

#[async_trait]
impl Handler for HttpHook {
    fn failure_policy(&self) -> FailurePolicy {
        self.policy
    }

    async fn run(&self, request: &Request) -> Result<Outcome, HandlerError> {
        tokio::time::timeout(self.timeout, self.exchange(request))
            .await
            .map_err(|_elapsed| HandlerError::TimedOut(HandlerKind::Http))?
    }
}

#[cfg(test)]
mod tests;

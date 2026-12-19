//! Host-supplied HTTP handlers using the native hook protocol (#277).

use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;
use verona_provider::http::{BodyError, HttpClient, HttpConfig, ProxyConfig};
use verona_types::{
    HttpEndpoint,
    endpoint::{HookUrl, IntoEndpoint},
};

use crate::{FailurePolicy, Handler, Outcome, Request};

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
    ) -> Result<Self, &'static str> {
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err("invalid HTTP hook timeout");
        }
        let endpoint = endpoint
            .into_endpoint()
            .map_err(|_| "invalid HTTP hook URL")?;
        let client = HttpClient::single_request(HttpConfig {
            connect_timeout: timeout,
            first_byte_timeout: None,
            idle_timeout: None,
            proxy: ProxyConfig::Disabled,
            max_error_body_bytes: 0,
            ..HttpConfig::default()
        })
        .map_err(|_| "cannot configure HTTP hook client")?;
        Ok(Self {
            client,
            endpoint,
            timeout,
            policy,
        })
    }

    async fn exchange(&self, request: &Request) -> Result<Outcome, String> {
        let post = self
            .client
            .post(self.endpoint.as_url().clone())
            .json(request);
        let response = self
            .client
            .send(post)
            .await
            .map_err(|error| match error.status() {
                Some(status) => format!("HTTP hook returned status {}", status.as_u16()),
                None => "HTTP hook request failed".to_owned(),
            })?;
        let body = response
            .bytes_limited(MAX_REPLY_BYTES)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge { .. } => "HTTP hook reply exceeded the byte limit",
                BodyError::Read(_) => "could not read HTTP hook reply",
            })?;
        let outcome: Outcome =
            serde_json::from_slice(&body).map_err(|_| "invalid HTTP hook reply")?;
        outcome.validate(request.event.point())?;
        Ok(outcome)
    }
}

#[async_trait]
impl Handler for HttpHook {
    fn failure_policy(&self) -> FailurePolicy {
        self.policy
    }

    async fn run(&self, request: &Request) -> Result<Outcome, String> {
        tokio::time::timeout(self.timeout, self.exchange(request))
            .await
            .map_err(|_| "HTTP hook timed out")?
    }
}

#[cfg(test)]
mod tests;

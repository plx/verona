//! Host-supplied HTTP handlers using the native hook protocol (#277).

use std::{fmt, time::Duration};

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::Url;
use tokio::time::Instant;
use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};

use crate::{FailurePolicy, Handler, Outcome, Request};

const MAX_REPLY_BYTES: usize = 64 * 1024;

/// A single POST to an explicit endpoint for each invocation. The JSON
/// body is the same [`Request`] recorded by the engine. A successful reply
/// must contain a single applicable [`Outcome`] of at most 64 KiB.
///
/// The client never retries, follows redirects or uses proxy settings from
/// the environment. A timeout cancels the local exchange. The remote server
/// may have received the event even when the run failed.
#[derive(Clone)]
pub struct HttpHook {
    client: HttpClient,
    endpoint: Url,
    timeout: Duration,
    policy: FailurePolicy,
}

impl fmt::Debug for HttpHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpHook")
            .field("timeout", &self.timeout)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl HttpHook {
    /// Use the given HTTP(S) endpoint and total exchange timeout. The
    /// failure policy affects only pre-tool failures in the engine.
    ///
    /// # Errors
    /// Rejects zero or unrepresentable timeouts, invalid URLs, URL
    /// credentials and fragments, and HTTP client configuration failures.
    #[expect(
        clippy::disallowed_methods,
        reason = "#762 decides: this only checks that the timeout fits in an Instant"
    )]
    pub fn new(
        endpoint: &str,
        timeout: Duration,
        policy: FailurePolicy,
    ) -> Result<Self, &'static str> {
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err("invalid HTTP hook timeout");
        }
        let endpoint = Url::parse(endpoint).map_err(|_| "invalid HTTP hook URL")?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || !endpoint.has_host()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.fragment().is_some()
        {
            return Err("expected an HTTP(S) hook URL without credentials or fragment");
        }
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
        let post = self.client.post(self.endpoint.clone()).json(request);
        let response = self
            .client
            .send(post)
            .await
            .map_err(|error| match error.status() {
                Some(status) => format!("HTTP hook returned status {}", status.as_u16()),
                None => "HTTP hook request failed".to_owned(),
            })?;
        let mut stream = response.into_byte_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|_| "could not read HTTP hook reply")?;
            append_chunk(&mut body, &chunk)?;
        }
        let outcome: Outcome =
            serde_json::from_slice(&body).map_err(|_| "invalid HTTP hook reply")?;
        outcome.validate(request.event.point())?;
        Ok(outcome)
    }
}

fn append_chunk(body: &mut Vec<u8>, chunk: &[u8]) -> Result<(), &'static str> {
    if chunk.len() > MAX_REPLY_BYTES.saturating_sub(body.len()) {
        return Err("HTTP hook reply exceeded the byte limit");
    }
    body.extend_from_slice(chunk);
    Ok(())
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

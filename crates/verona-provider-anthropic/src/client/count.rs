//! Anthropic's reference token count for the scheduled drift check (#225, #245).
//!
//! The engine never calls this. It estimates its requests offline. The token
//! drift check (`crates/verona-tokens/tests/token_drift.rs`) compares those
//! offline estimates with the counts this module asks the API for.

use std::sync::Arc;

use verona_tokens::estimator::{
    CountRequest, EstimateError, EstimatorRegistry, Precision, TokenEstimate, TokenEstimator,
    TokenizerFamily,
};

use verona_provider::adapter::Credentials;
use verona_provider::http::BodyError;
use verona_provider::ratelimit::{QuotaScope, TokenBudget};
use verona_types::ModelId;

use super::AnthropicClient;
use crate::error::map_http_error;
use verona_types::ANTHROPIC_ADAPTER;

/// The most bytes of a count response read before it is refused.
const MAX_COUNT_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Debug)]
struct AnthropicEstimator<'a> {
    client: &'a AnthropicClient,
    credentials: &'a Credentials,
    offline: Arc<dyn TokenEstimator>,
}

impl AnthropicClient {
    /// An estimator with local text counts for `model` and Anthropic reference
    /// counts for whole requests. Calling [`TokenEstimator::count_request`]
    /// posts the request's model, system text, messages and tools to
    /// `/v1/messages/count_tokens` using this client's base URL, timeouts and
    /// auth. Dropping the future cancels the HTTP operation.
    ///
    /// This exists for the scheduled token drift check
    /// (`crates/verona-tokens/tests/token_drift.rs`). The engine does not use it.
    #[must_use]
    pub fn token_estimator<'a>(
        &'a self,
        model: &ModelId,
        credentials: &'a Credentials,
    ) -> impl TokenEstimator + 'a {
        AnthropicEstimator {
            client: self,
            credentials,
            offline: EstimatorRegistry::default().estimator_for(&ANTHROPIC_ADAPTER, model.as_str()),
        }
    }
}

#[async_trait::async_trait]
impl TokenEstimator for AnthropicEstimator<'_> {
    fn family(&self) -> &TokenizerFamily {
        self.offline.family()
    }

    fn count_text(&self, text: &str) -> TokenEstimate {
        self.offline.count_text(text)
    }

    async fn count_request(
        &self,
        request: &CountRequest,
    ) -> Result<Option<TokenEstimate>, EstimateError> {
        #[derive(serde::Deserialize)]
        struct Count {
            input_tokens: u64,
        }

        let mut body = serde_json::json!({
            "model": request.model,
            "messages": request.messages.iter().map(|message| serde_json::json!({
                "role": message.role,
                "content": message.text,
            })).collect::<Vec<_>>(),
        });
        if let Some(system) = &request.system {
            body["system"] = serde_json::Value::String(system.clone());
        }
        if !request.tools.is_empty() {
            body["tools"] = serde_json::Value::Array(
                request
                    .tools
                    .iter()
                    .map(|tool| serde_json::from_str(tool))
                    .collect::<Result<_, _>>()
                    .map_err(backend_error)?,
            );
        }
        let mut url = self.client.messages_url().clone();
        url.path_segments_mut()
            .map_err(|()| EstimateError::Backend {
                message: "the base URL cannot have a path".to_owned(),
                source: None,
            })?
            .push("count_tokens");
        let request = self
            .client
            .build_post(
                url,
                &ANTHROPIC_ADAPTER,
                &[("anthropic-version".into(), crate::wire::API_VERSION.into())],
                serde_json::to_vec(&body).map_err(backend_error)?.into(),
                self.credentials,
            )
            .map_err(backend_error)?;
        // Anthropic gives token counting a request limit separate from Messages generation.
        let response = self
            .client
            .http()
            .execute_model(
                request,
                QuotaScope::new("anthropic/count_tokens"),
                self.credentials.clone(),
                TokenBudget {
                    input: 0,
                    output: 0,
                },
            )
            .await
            .map_err(map_http_error)
            .map_err(backend_error)?;
        let bytes = response
            .bytes_limited(MAX_COUNT_RESPONSE_BYTES)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge { .. } => {
                    backend_error(std::io::Error::other("count response exceeds 64 KiB"))
                }
                BodyError::Read(error) => backend_error(map_http_error(error)),
            })?;
        let count: Count = serde_json::from_slice(&bytes).map_err(backend_error)?;
        Ok(Some(TokenEstimate::new(
            count.input_tokens,
            Precision::Exact,
        )))
    }
}

fn backend_error(error: impl std::error::Error + Send + Sync + 'static) -> EstimateError {
    EstimateError::Backend {
        message: error.to_string(),
        source: Some(Box::new(error)),
    }
}

//! Anthropic's whole-request token count through the shared HTTP client (#225).

use std::sync::Arc;

use verona_tokens::endpoint::{LoweredCountRequest, anthropic_count_body};
use verona_tokens::estimator::{
    CountRequest, EstimateError, EstimatorRegistry, Precision, TokenEstimate, TokenEstimator,
    TokenizerFamily,
};

use futures::StreamExt;
use verona_provider::adapter::Credentials;
use verona_provider::request::ModelId;

use super::AnthropicClient;
use crate::error::map_http_error;
use crate::lower::PROVIDER;

const COUNT_BETA: &str = "token-counting-2024-11-01";

#[derive(Debug)]
struct AnthropicEstimator<'a> {
    client: &'a AnthropicClient,
    credentials: &'a Credentials,
    offline: Arc<dyn TokenEstimator>,
}

impl AnthropicClient {
    /// An estimator with local text counts for `model` and Anthropic reference
    /// counts for full inputs. Calling [`TokenEstimator::count_lowered`] posts
    /// the frozen request's input to `/v1/messages/count_tokens` using this
    /// client's base URL, timeouts, auth and request-specific beta headers.
    /// Dropping the future cancels the HTTP operation.
    #[must_use]
    pub fn token_estimator<'a>(
        &'a self,
        model: &ModelId,
        credentials: &'a Credentials,
    ) -> impl TokenEstimator + 'a {
        AnthropicEstimator {
            client: self,
            credentials,
            offline: EstimatorRegistry::default().estimator_for(PROVIDER, model.as_str()),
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
        self.count_lowered(LoweredCountRequest {
            adapter: PROVIDER,
            headers: &[("anthropic-version".into(), crate::wire::API_VERSION.into())],
            body: &serde_json::to_vec(&body).map_err(backend_error)?,
        })
        .await
    }

    async fn count_lowered(
        &self,
        input: LoweredCountRequest<'_>,
    ) -> Result<Option<TokenEstimate>, EstimateError> {
        #[derive(serde::Deserialize)]
        struct Count {
            input_tokens: u64,
        }

        let body = anthropic_count_body(input.body).map_err(backend_error)?;
        let mut url = self.client.messages_url().clone();
        url.path_segments_mut()
            .map_err(|()| EstimateError::Backend {
                message: "the base URL cannot have a path".to_owned(),
                source: None,
            })?
            .push("count_tokens");
        let mut request = self
            .client
            .build_post(
                url,
                input.adapter,
                input.headers,
                body.into(),
                self.credentials,
            )
            .map_err(backend_error)?;
        // Preserve the selected feature betas and add the count compatibility
        // flag used by Anthropic's beta SDK. Stable counting needs no flag.
        if request.headers().contains_key("anthropic-beta") {
            let mut flags: Vec<_> = input
                .headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
                .flat_map(|(_, value)| value.split(','))
                .map(str::trim)
                .filter(|flag| !flag.is_empty())
                .collect();
            if !flags.contains(&COUNT_BETA) {
                flags.push(COUNT_BETA);
            }
            let header = http::HeaderValue::from_str(&flags.join(",")).map_err(backend_error)?;
            request.headers_mut().insert("anthropic-beta", header);
        }
        // Anthropic gives token counting a request limit separate from Messages generation.
        let response = self
            .client
            .http()
            .execute_model(
                request,
                "anthropic/count_tokens",
                self.credentials.clone(),
                verona_provider::ratelimit::TokenBudget {
                    input: 0,
                    output: 0,
                },
            )
            .await
            .map_err(map_http_error)
            .map_err(backend_error)?;
        let mut chunks = response.into_byte_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(map_http_error).map_err(backend_error)?;
            if bytes.len().saturating_add(chunk.len()) > 64 * 1024 {
                return Err(backend_error(std::io::Error::other(
                    "count response exceeds 64 KiB",
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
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

//! Bounded standalone Responses compaction and binding of the returned window (#586).

use std::{fmt, sync::Arc};

use reqwest::header::{ACCEPT, HeaderValue};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use verona_provider::{
    adapter::{LoweredRequest, ProviderAdapter},
    error::{ErrorDetail, LowerError, ProviderError},
    http::{BodyError, HttpResponse},
    ratelimit::{QuotaScope, TokenBudget},
    request::CanonicalRequest,
};
use verona_provider_openai::error::map_http_error;
use verona_types::{ByteSize, ProviderRequestId};

use super::{
    Conversation,
    chain::cancellable,
    prepare::{self, Material, Prefix},
    unsupported,
};

const MAX_BYTES: usize = 16 * 1024 * 1024;

/// The exact request for `POST /responses/compact`, with no response ID.
pub struct CompactRequest<'a> {
    conversation: &'a mut Conversation,
    request: &'a CanonicalRequest,
    lowered: LoweredRequest,
}

/// The provider's attribution and opaque output. The compaction ID does
/// not identify a response that can be continued.
pub struct Compaction {
    id: String,
    request_id: Option<ProviderRequestId>,
    created_at: i64,
    usage: Value,
    output: Arc<[Value]>,
}

impl fmt::Debug for Compaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Compaction")
            .field("items", &self.output.len())
            .finish_non_exhaustive()
    }
}

impl Compaction {
    /// Identifier of this compaction operation.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Request identifier from the HTTP response.
    #[must_use]
    pub fn request_id(&self) -> Option<&ProviderRequestId> {
        self.request_id.as_ref()
    }

    /// Unix timestamp returned by the provider.
    #[must_use]
    pub fn created_at(&self) -> i64 {
        self.created_at
    }

    /// Original provider accounting, including any cache breakdown.
    #[must_use]
    pub fn usage(&self) -> &Value {
        &self.usage
    }

    /// The returned window in provider order. This may include sensitive
    /// opaque content. Keep canonical history for recovery and use the same
    /// conversation to apply it only to the original prefix.
    #[must_use]
    pub fn output(&self) -> &[Value] {
        &self.output
    }
}

impl Conversation {
    /// Prepare standalone compaction of the full input. Generation controls
    /// do not apply. Tool definitions remain in the canonical preamble for
    /// subsequent turns. The request records their omission on this endpoint.
    ///
    /// # Errors
    /// Rejects invalid input, unsupported models and unavailable capabilities.
    pub fn compact<'a>(
        &'a mut self,
        request: &'a CanonicalRequest,
    ) -> Result<CompactRequest<'a>, LowerError> {
        if !self.profile.compact || request.model != self.model {
            return Err(unsupported("compaction model"));
        }
        let lowered = prepare::compact(self.client.lower(request)?, request)?;
        Ok(CompactRequest {
            conversation: self,
            request,
            lowered,
        })
    }
}

impl CompactRequest<'_> {
    /// Exact JSON request and its source map, before dispatch.
    #[must_use]
    pub fn lowered(&self) -> &LoweredRequest {
        &self.lowered
    }

    /// Submit once. Clear the old connection and bind a successful window
    /// to this original history, so the next turn starts a new chain.
    ///
    /// # Errors
    /// Returns cancellation, transport errors, oversized windows and
    /// malformed compaction responses. Never installs a partial window.
    pub async fn send(self, cancel: CancellationToken) -> Result<Compaction, ProviderError> {
        let Self {
            conversation,
            request,
            lowered,
        } = self;
        conversation.disconnect();
        let mut post = conversation
            .client
            .transport
            .build_request(&lowered, &conversation.credentials)?;
        post.url_mut()
            .path_segments_mut()
            .map_err(|()| {
                ProviderError::InvalidRequest(ErrorDetail::new("invalid compaction URL"))
            })?
            .push("compact");
        post.headers_mut()
            .insert(ACCEPT, HeaderValue::from_static("application/json"));
        let budget = TokenBudget::for_request(&lowered);
        let result = cancellable(&cancel, async {
            let response = conversation
                .http
                .execute_model(
                    post,
                    QuotaScope::for_adapter(&lowered.adapter.id),
                    conversation.credentials.clone(),
                    budget,
                )
                .await
                .map_err(map_http_error)?;
            read(response).await
        })
        .await?;
        conversation.prefix = Some(Prefix::new(
            request,
            Material::Window(Arc::clone(&result.output)),
        ));
        Ok(result)
    }
}

#[derive(Deserialize)]
struct Resource {
    object: String,
    id: String,
    created_at: i64,
    output: Vec<Value>,
    usage: Value,
}

fn valid_window(output: &[Value]) -> bool {
    let mut compacted = false;
    for item in output {
        match item["type"].as_str() {
            None | Some("") => return false,
            Some("compaction") => {
                if item["id"].as_str().is_none_or(str::is_empty)
                    || item["encrypted_content"]
                        .as_str()
                        .is_none_or(|value| value.is_empty() || value.len() > 10_485_760)
                {
                    return false;
                }
                compacted = true;
            }
            Some(_) => {}
        }
    }
    compacted
}

async fn read(response: HttpResponse) -> Result<Compaction, ProviderError> {
    let request_id = response.request_id().cloned();
    let fail = |message| ProviderError::Server {
        detail: ErrorDetail {
            request_id: request_id.clone(),
            ..ErrorDetail::new(message)
        },
        should_retry: None,
    };
    let body = response
        .bytes_limited(MAX_BYTES)
        .await
        .map_err(|error| match error {
            BodyError::TooLarge { .. } => fail(format!(
                "compaction response exceeds {}",
                ByteSize::from_len(MAX_BYTES)
            )),
            BodyError::Read(error) => map_http_error(error),
        })?;
    let invalid = || fail("invalid compaction response".into());
    #[expect(
        clippy::map_err_ignore,
        reason = "serde's error can quote the compacted conversation"
    )]
    let resource: Resource = serde_json::from_slice(&body).map_err(|_| invalid())?;
    if resource.object != "response.compaction"
        || resource.id.is_empty()
        || !valid_window(&resource.output)
        || !["input_tokens", "output_tokens", "total_tokens"]
            .iter()
            .all(|key| resource.usage[*key].is_u64())
    {
        return Err(invalid());
    }
    Ok(Compaction {
        id: resource.id,
        request_id,
        created_at: resource.created_at,
        usage: resource.usage,
        output: resource.output.into(),
    })
}

impl fmt::Debug for CompactRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompactRequest")
            .field("model", &self.lowered.model)
            .finish_non_exhaustive()
    }
}

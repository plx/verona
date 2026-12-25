//! One host-owned Open Responses conversation on an exact deployment (#586).

use std::{fmt, pin::pin};

use futures::{
    StreamExt, TryStreamExt,
    future::{self, Either},
    stream::{self, BoxStream},
};
use tokio_util::sync::CancellationToken;
use verona_content::item::Item;
use verona_provider::{
    adapter::{Credentials, LoweredRequest, ProviderAdapter},
    error::{ErrorDetail, LowerError, ProviderError},
    event::{DecodedResponse, ProviderEvent, StopReason},
    http::HttpClient,
    ratelimit::{QuotaScope, RateLimitKey, TokenBudget},
    request::{CanonicalRequest, RequestItem, RequestSourceRef},
    ws::{WsClient, WsConnection, WsResponse},
};
use verona_provider_openai::{client::ClientError, stream::StreamDecoder};
use verona_types::ModelId;

use super::{
    OpenResponsesClient, OpenResponsesError, Profile,
    prepare::{self, Material, Prefix},
    unsupported,
};

/// One serial sequence of calls. Keep this value private to one session and
/// epoch. It owns the deployment, model, credentials and any live socket.
/// There is no global response cache. Recreate it on restart or account change.
pub struct Conversation {
    pub(super) client: OpenResponsesClient,
    pub(super) model: ModelId,
    pub(super) credentials: Credentials,
    pub(super) profile: Profile,
    pub(super) http: HttpClient,
    ws: WsClient,
    socket: Option<WsConnection>,
    pub(super) prefix: Option<Prefix>,
}

impl fmt::Debug for Conversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Conversation")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl OpenResponsesClient {
    /// Open an in-memory session for a model configured with
    /// [`Feature::WebSocket`](super::Feature::WebSocket) or
    /// [`Feature::Compaction`](super::Feature::Compaction). No network I/O.
    ///
    /// # Errors
    /// Rejects unconfigured models and invalid transport configuration.
    pub fn conversation(
        &self,
        model: impl Into<ModelId>,
        credentials: Credentials,
    ) -> Result<Conversation, OpenResponsesError> {
        let model = model.into();
        let profile = self
            .models
            .get(&model)
            .copied()
            .ok_or(OpenResponsesError::Model)?;
        if model.as_str().trim().is_empty() || !(profile.websocket || profile.compact) {
            return Err(OpenResponsesError::Model);
        }
        let config = self.http.config();
        let http = HttpClient::single_request(config.clone())
            .map_err(ClientError::Http)?
            .with_rate_limits(self.http.rate_limits().clone());
        Ok(Conversation {
            client: self.clone(),
            model,
            credentials,
            profile,
            http,
            ws: WsClient::new(config.clone()).map_err(ClientError::Http)?,
            socket: None,
            prefix: None,
        })
    }
}

impl Conversation {
    /// Forget any ephemeral continuation or compacted window. The next call
    /// sends full canonical history on a fresh connection.
    pub fn disconnect(&mut self) {
        self.socket = None;
        self.prefix = None;
    }

    /// Prepare one WebSocket turn from **full** canonical history. Reserve an
    /// original entry reference for this reply. The next request can continue
    /// only if it contains that exact assistant entry after the same prefix.
    ///
    /// # Errors
    /// Rejects unsupported models, reused output references and invalid history.
    pub fn turn<'a>(
        &'a mut self,
        request: &'a CanonicalRequest,
        reply: impl Into<RequestSourceRef>,
    ) -> Result<Turn<'a>, LowerError> {
        if !self.profile.websocket || request.model != self.model {
            return Err(unsupported("WebSocket model"));
        }
        let reply = reply.into();
        if reply.as_str().is_empty() || request.sources().any(|source| *source == reply) {
            return Err(unsupported("invalid or reused reply source"));
        }
        let lowered =
            prepare::websocket(self.client.lower(request)?, request, self.prefix.as_ref())?;
        Ok(Turn {
            conversation: self,
            request,
            reply,
            lowered,
        })
    }

    async fn send(
        &mut self,
        input: &LoweredRequest,
        cancel: CancellationToken,
    ) -> Result<WsResponse, ProviderError> {
        let socket = self.socket.take();
        self.prefix = None;
        let request = self
            .client
            .transport
            .build_request(input, &self.credentials)?;
        let quota = QuotaScope::for_adapter(&input.adapter.id);
        let key = RateLimitKey::new(quota, request.url(), &self.credentials);
        let budget = TokenBudget::for_request(input);
        let reservation = cancellable(&cancel, async {
            self.http
                .rate_limits()
                .acquire(key, budget)
                .await
                .map_err(ProviderError::Admission)
        })
        .await?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the body is JSON that this crate wrote, and the UTF-8 error holds the whole conversation"
        )]
        let payload = String::from_utf8(input.body.to_vec())
            .map_err(|_| invalid("invalid WebSocket payload"))?;
        if let Some(socket) = socket {
            return socket.send(payload, cancel).await;
        }
        let mut url = request.url().clone();
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .map_err(|()| invalid("invalid WebSocket URL"))?;
        let mut headers = request.headers().clone();
        headers.remove(reqwest::header::ACCEPT);
        headers.remove(reqwest::header::CONTENT_TYPE);
        self.ws
            .send_with_reservation(url, headers, payload, cancel, Some(reservation))
            .await
    }
}

fn invalid(message: &str) -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail::new(message))
}

/// A frozen `response.create` message and its exclusive connection lease.
pub struct Turn<'a> {
    conversation: &'a mut Conversation,
    request: &'a CanonicalRequest,
    reply: RequestSourceRef,
    lowered: LoweredRequest,
}

impl<'a> Turn<'a> {
    /// Exact UTF-8 message and source attribution, before dispatch.
    #[must_use]
    pub fn lowered(&self) -> &LoweredRequest {
        &self.lowered
    }

    /// Dispatch once. Drain through the end of the stream to enable reuse.
    /// An error, cancellation or dropped in-flight stream discards the chain.
    /// The caller decides if and when to retry from canonical history.
    pub fn stream(
        self,
        cancel: CancellationToken,
    ) -> BoxStream<'a, Result<ProviderEvent, ProviderError>> {
        let Self {
            conversation,
            request,
            reply,
            lowered,
        } = self;
        let open = async move {
            let response = conversation.send(&lowered, cancel).await?;
            let decoder = StreamDecoder::new()
                .with_provider(&lowered.adapter.id)
                .with_request_id(response.request_id().cloned());
            Ok::<_, ProviderError>(response.decode_turn(decoder, move |socket, result| {
                conversation.socket = Some(socket);
                conversation.prefix = completed(request, reply, result);
            }))
        };
        stream::once(open).try_flatten().boxed()
    }
}

fn completed(
    request: &CanonicalRequest,
    reply: RequestSourceRef,
    result: DecodedResponse,
) -> Option<Prefix> {
    let id = result.response_id?;
    if id.is_empty()
        || result.blocks.is_empty()
        || !matches!(result.stop, Some(StopReason::EndTurn | StopReason::ToolUse))
    {
        return None;
    }
    let mut prefix = Prefix::new(request, Material::Previous(id));
    prefix
        .items
        .push(RequestItem::new(reply, Item::assistant(result.blocks)));
    Some(prefix)
}

pub(super) async fn cancellable<T>(
    cancel: &CancellationToken,
    operation: impl Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    match future::select(pin!(cancel.cancelled()), pin!(operation)).await {
        Either::Left(_) => Err(ProviderError::Cancelled),
        Either::Right((result, _)) => result,
    }
}

impl fmt::Debug for Turn<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Turn")
            .field("model", &self.lowered.model)
            .finish_non_exhaustive()
    }
}

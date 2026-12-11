//! Stream transport and connection-owned subscriptions (#286).

use std::{collections::BTreeMap, io};

use futures::{
    StreamExt, future,
    stream::{self, AbortHandle, BoxStream, SelectAll},
};
use jsonrpsee::types::{ErrorCode, ErrorObjectOwned, Notification};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_util::codec::{FramedRead, LinesCodec, LinesCodecError};
use verona_model::id::SessionId;

use super::{FeedItem, Initialized, MAX_FRAME_LEN, Subscribe, WireEngine, rpc};

pub(super) struct Connection<'a, E: WireEngine> {
    pub(super) engine: &'a E,
    pub(super) initialized: Option<Initialized>,
    pub(super) sessions: BTreeMap<SessionId, E::Session>,
    subscriptions: BTreeMap<SessionId, AbortHandle>,
    feeds: SelectAll<BoxStream<'static, (SessionId, Option<Value>)>>,
}

fn note(method: &'static str, params: impl serde::Serialize) -> Value {
    json!(Notification::new(method.into(), params))
}

impl<E: WireEngine> Connection<'_, E> {
    pub(super) fn stop(&mut self, session: SessionId) {
        if let Some(handle) = self.subscriptions.remove(&session) {
            handle.abort();
        }
    }

    pub(super) fn follow(&mut self, sub: Subscribe) -> Result<(), ErrorObjectOwned> {
        let negotiated = |cap| {
            self.initialized
                .as_ref()
                .is_some_and(|h| h.capabilities.iter().any(|name| name == cap))
        };
        let previews = negotiated("live_previews");
        let subscription = self
            .engine
            .subscribe(sub, negotiated("pending_approvals"))
            .map_err(|e| ErrorObjectOwned::owned(-32004, &e.message, Some(&e)))?;
        let session = sub.session;
        if let Some(handle) = subscription.active {
            self.sessions.insert(session, handle);
        }
        // An error ends this subscription even if another source (such as
        // pending approvals) would otherwise keep the merged stream alive.
        let until_error = stream::unfold(Some(subscription.feed), |feed| async move {
            let mut feed = feed?;
            let item = feed.next().await?;
            let next = item.is_ok().then_some(feed);
            Some((item, next))
        });
        let frames = until_error
            .filter_map(move |item| {
                let frame = match item {
                    Ok(FeedItem::Event(event)) if event.is_durable() || previews => {
                        Some(note("session/event", event))
                    }
                    Ok(FeedItem::Event(_)) => None,
                    Ok(FeedItem::Approvals(snapshot)) => Some(note("session/approvals", snapshot)),
                    Err(error) => Some(note(
                        "session/subscription_error",
                        json!({ "session":session, "error":error }),
                    )),
                };
                future::ready(frame.map(|value| (session, Some(value))))
            })
            .chain(stream::once(future::ready((session, None))));
        self.stop(session);
        let (feed, abort) = stream::abortable(frames);
        self.subscriptions.insert(session, abort);
        self.feeds.push(feed.boxed());
        Ok(())
    }
}

/// Serves JSON-RPC until the peer closes its input. Replies and event frames
/// share one flushed writer. Dropping this future releases its subscriptions.
///
/// # Errors
///
/// Returns a stream I/O error if reading or writing the transport fails.
pub async fn serve<E: WireEngine>(
    engine: &E,
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    let mut connection = Connection {
        engine,
        initialized: None,
        sessions: BTreeMap::new(),
        subscriptions: BTreeMap::new(),
        feeds: SelectAll::new(),
    };
    let mut input = FramedRead::new(input, LinesCodec::new_with_max_length(MAX_FRAME_LEN));
    loop {
        let frame = tokio::select! {
            item = input.next() => match item {
                None => return output.shutdown().await,
                Some(Ok(line)) => match serde_json::from_str(&line) {
                    Ok(value) => connection.frame(value).await,
                    Err(_) => Some(rpc::failure(&Value::Null, &rpc::standard(ErrorCode::ParseError))),
                },
                Some(Err(error)) => {
                    let code = match error {
                        LinesCodecError::MaxLineLengthExceeded => ErrorCode::OversizedRequest,
                        LinesCodecError::Io(e) if e.kind() == io::ErrorKind::InvalidData => ErrorCode::ParseError,
                        LinesCodecError::Io(e) => return Err(e),
                    };
                    write(&mut output, &rpc::failure(&Value::Null, &rpc::standard(code))).await?;
                    return output.shutdown().await;
                }
            },
            item = connection.feeds.next(), if !connection.feeds.is_empty() => match item {
                Some((_, Some(frame))) => Some(frame),
                Some((session, None)) => {
                    connection.subscriptions.remove(&session);
                    Some(note("session/subscription_closed", json!({ "session":session })))
                }
                None => None,
            }
        };
        if let Some(frame) = frame {
            write(&mut output, &frame).await?;
        }
    }
}

async fn write(output: &mut (impl AsyncWrite + Unpin), value: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    output.write_all(&bytes).await?;
    output.flush().await
}

/// Serves one client on process stdin and stdout. Logging belongs on stderr.
///
/// # Errors
///
/// Returns an I/O error if the standard streams fail.
pub async fn serve_stdio(engine: &impl WireEngine) -> io::Result<()> {
    serve(engine, tokio::io::stdin(), tokio::io::stdout()).await
}

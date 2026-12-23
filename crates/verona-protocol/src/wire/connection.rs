//! Stream transport and connection-owned subscriptions (#286).

use std::{collections::BTreeMap, io, sync::Arc};

use futures::{
    FutureExt, StreamExt,
    future::{self, BoxFuture},
    stream::{self, AbortHandle, BoxStream, FuturesOrdered, FuturesUnordered, SelectAll},
};
use jsonrpsee::types::{ErrorCode, Notification};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_util::codec::{FramedRead, LinesCodec, LinesCodecError};
use verona_model::id::SessionId;

use super::{
    EVENT, FeedItem, Initialized, LIVE_PREVIEWS, MAX_FRAME_LEN, SUBSCRIPTION_CLOSED,
    SUBSCRIPTION_ERROR, Subscription, WireEngine, WireSession,
    rpc::{self, Attached, Step},
};
use crate::command::Interaction;

pub(super) struct Connection<'a, E: WireEngine> {
    pub(super) engine: &'a E,
    pub(super) initialized: Option<Initialized>,
    pub(super) sessions: BTreeMap<SessionId, E::Session>,
    pub(super) submissions: Arc<tokio::sync::Semaphore>,
    pub(super) steering: Arc<tokio::sync::Semaphore>,
    subscriptions: BTreeMap<SessionId, AbortHandle>,
    feeds: SelectAll<BoxStream<'static, (SessionId, Option<Value>)>>,
}

fn note(method: &'static str, params: impl serde::Serialize) -> Value {
    json!(Notification::new(method.into(), params))
}

/// Frames that could not finish when they arrived.
struct Parked<'a, E: WireEngine> {
    /// Dispatched frames whose replies wait for a writer.
    replies: FuturesUnordered<BoxFuture<'a, Option<Value>>>,
    attaching: Attaching<'a, E::Session>,
}

/// Frames whose remaining requests wait for a session.
struct Attaching<'a, S> {
    /// Frames whose session is opening.
    opening: FuturesUnordered<BoxFuture<'a, Attached<'a, S>>>,
    /// Frames whose subscription is being set up. Subscriptions take effect
    /// in the order they started, and no new frame is read until then.
    following: FuturesOrdered<BoxFuture<'a, Attached<'a, S>>>,
}

impl<'a, S> Attaching<'a, S> {
    /// Waits for an open or a subscribe to finish. Returns `None` when there
    /// is none.
    async fn next(&mut self) -> Option<Attached<'a, S>> {
        tokio::select! {
            Some(followed) = self.following.next() => Some(followed),
            Some(opened) = self.opening.next() => Some(opened),
            else => None,
        }
    }
}

impl<'a, E: WireEngine> Parked<'a, E> {
    /// Advances a frame as far as it goes without waiting and parks the rest.
    /// Returns the frame's reply if it is already complete.
    fn advance(
        &mut self,
        connection: &mut Connection<'a, E>,
        mut step: Step<'a, E::Session>,
    ) -> Option<Value> {
        loop {
            match step {
                Step::Reply(mut reply) => {
                    // Complete ordinary synchronous requests in input order. Park
                    // a receipt that needs more time and keep serving this client.
                    return if let Some(frame) = reply.as_mut().now_or_never() {
                        frame
                    } else {
                        self.replies.push(reply);
                        None
                    };
                }
                Step::Open(mut open) => {
                    // An open that is ready at once continues the frame now.
                    // Verona's engine opens on a blocking thread, so it parks.
                    let Some(opened) = open.as_mut().now_or_never() else {
                        self.attaching.opening.push(open);
                        return None;
                    };
                    step = connection.resume(opened);
                }
                Step::Follow(mut follow) => {
                    let Some(followed) = follow.as_mut().now_or_never() else {
                        self.attaching.following.push_back(follow);
                        return None;
                    };
                    step = connection.resume(followed);
                }
            }
        }
    }
}

impl<E: WireEngine> Connection<'_, E> {
    pub(super) fn stop(&mut self, session: SessionId) {
        if let Some(handle) = self.subscriptions.remove(&session) {
            handle.abort();
        }
    }

    pub(super) fn negotiated(&self, capability: &str) -> bool {
        self.initialized
            .as_ref()
            .is_some_and(|h| h.capabilities.iter().any(|name| name == capability))
    }

    /// Replaces the session's feed on this connection with a new subscription
    /// and attaches its writer, if it has one.
    pub(super) fn follow(
        &mut self,
        session: SessionId,
        mut subscription: Subscription<E::Session>,
    ) {
        let previews = self.negotiated(LIVE_PREVIEWS);
        let approvals = self.negotiated(Interaction::Approvals.capability());
        let questions = self.negotiated(Interaction::Questions.capability());
        if let Some(handle) = subscription.active {
            if questions && let Some(updates) = handle.questions() {
                subscription.feed = stream::select(
                    subscription.feed,
                    updates.map(|snapshot| Ok(FeedItem::Questions(snapshot))),
                )
                .boxed();
            }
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
                        Some(note(EVENT, event))
                    }
                    Ok(FeedItem::Event(_) | FeedItem::PreviewGap) => None,
                    Ok(FeedItem::Questions(snapshot)) => {
                        questions.then(|| note(Interaction::Questions.notification(), snapshot))
                    }
                    Ok(FeedItem::Approvals(snapshot)) => {
                        approvals.then(|| note(Interaction::Approvals.notification(), snapshot))
                    }
                    Err(error) => Some(note(
                        SUBSCRIPTION_ERROR,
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
    }
}

/// Serves JSON-RPC until the peer closes its input, then finishes the opens
/// still in flight, and the rest of their frames, so each gets its reply.
/// Replies and event frames share one flushed writer. Dropping this future
/// releases its subscriptions and cancels those opens.
///
/// A subscribe reads the journal. Until it is ready, the connection reads no
/// further frame, so a later request finds the session attached. Other
/// subscriptions keep delivering meanwhile.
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
        submissions: Arc::new(tokio::sync::Semaphore::new(64)),
        // A queue of commands waiting for idle must leave room to answer or interrupt the active turn.
        steering: Arc::new(tokio::sync::Semaphore::new(16)),
        subscriptions: BTreeMap::new(),
        feeds: SelectAll::new(),
    };
    let mut parked = Parked {
        replies: FuturesUnordered::new(),
        attaching: Attaching {
            opening: FuturesUnordered::new(),
            following: FuturesOrdered::new(),
        },
    };
    let mut input = FramedRead::new(input, LinesCodec::new_with_max_length(MAX_FRAME_LEN));
    loop {
        let frame = tokio::select! {
            item = input.next(), if parked.attaching.following.is_empty() => match item {
                None => {
                    // Each open the client sent still gets its reply, and so
                    // does a subscribe that waited for one.
                    while let Some(attached) = parked.attaching.next().await {
                        let step = connection.resume(attached);
                        if let Some(frame) = parked.advance(&mut connection, step) {
                            write(&mut output, &frame).await?;
                        }
                    }
                    while let Some(Some(frame)) = parked.replies.next().now_or_never() {
                        if let Some(frame) = frame {
                            write(&mut output, &frame).await?;
                        }
                    }
                    return output.shutdown().await;
                },
                Some(Ok(line)) => match serde_json::from_str(&line) {
                    Ok(value) => {
                        let step = connection.frame(value);
                        parked.advance(&mut connection, step)
                    },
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
            frame = parked.replies.next(), if !parked.replies.is_empty() => frame.flatten(),
            Some(attached) = parked.attaching.next() => {
                let step = connection.resume(attached);
                parked.advance(&mut connection, step)
            }
            item = connection.feeds.next(), if !connection.feeds.is_empty() => match item {
                Some((_, Some(frame))) => Some(frame),
                Some((session, None)) => {
                    connection.subscriptions.remove(&session);
                    Some(note(SUBSCRIPTION_CLOSED, json!({ "session":session })))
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

//! JSON-RPC framing-independent request dispatch (#286).

use futures::{
    FutureExt,
    future::{self, BoxFuture},
};
use jsonrpsee::types::{ErrorCode, ErrorObjectOwned, TwoPointZero};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use verona_model::id::SessionId;

use super::{
    ATTACHMENT_PATHS, INITIALIZE, Initialize, Initialized, LIVE_PREVIEWS, SUBSCRIBE, SessionRef,
    Subscribe, Subscription, UNSUBSCRIBE, VERSION, WireEngine, WireSession, available_commands,
    connection::Connection,
};
use crate::{
    command::{ClientCommand, Command, Interaction},
    event::{ErrorInfo, ErrorKind, Rejection},
};

type Reply = Result<Value, ErrorObjectOwned>;
type PendingReply = BoxFuture<'static, Reply>;
type Opening<'a, S> = BoxFuture<'a, Result<S, Rejection>>;
type Following<'a, S> = BoxFuture<'a, Result<Subscription<S>, ErrorInfo>>;

fn complete(value: Value) -> PendingReply {
    future::ready(Ok(value)).boxed()
}
pub(super) fn failure(id: &Value, error: &ErrorObjectOwned) -> Value {
    json!({"jsonrpc":TwoPointZero, "id":id, "error":error})
}

/// Formats one request's reply. A notification, which has no ID, gets none.
fn respond(id: Option<Value>, result: Reply) -> Option<Value> {
    id.map(|id| match result {
        Ok(value) => json!({"jsonrpc":TwoPointZero, "id":id, "result":value}),
        Err(error) => failure(&id, &error),
    })
}

pub(super) fn standard(code: ErrorCode) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(code.code(), code.message(), None::<()>)
}

fn invalid(message: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(ErrorCode::InvalidParams.code(), message, None::<()>)
}

fn decode<T: DeserializeOwned>(params: Value) -> Result<T, ErrorObjectOwned> {
    serde_json::from_value(params).map_err(|e| invalid(e.to_string()))
}

fn rejected(rejection: &Rejection) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(-32003, &rejection.error.message, Some(rejection))
}

fn unavailable(message: &str) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(-32001, message, None::<()>)
}

/// What a frame still needs once the connection has applied what it can.
pub(super) enum Step<'a, S> {
    /// Every request is dispatched. This yields the frame's reply, if any.
    Reply(BoxFuture<'a, Option<Value>>),
    /// A session is opening, and the rest of the frame waits for it.
    Open(BoxFuture<'a, Attached<'a, S>>),
    /// A subscription is being set up, and every later request waits for it.
    Follow(BoxFuture<'a, Attached<'a, S>>),
}

/// A finished open or subscribe, with the remainder of the frame that waited
/// for it.
pub(super) struct Attached<'a, S> {
    id: Option<Value>,
    outcome: Outcome<S>,
    frame: Frame<'a>,
}

enum Outcome<S> {
    Opened(Result<S, Rejection>),
    Followed(SessionId, Result<Subscription<S>, ErrorInfo>),
}

/// A frame's dispatched replies and the requests not yet dispatched.
pub(super) struct Frame<'a> {
    batch: bool,
    replies: Vec<BoxFuture<'a, Option<Value>>>,
    rest: std::vec::IntoIter<Value>,
}

impl<'a> Frame<'a> {
    fn finish(mut self) -> BoxFuture<'a, Option<Value>> {
        if !self.batch {
            return self
                .replies
                .pop()
                .unwrap_or_else(|| future::ready(None).boxed());
        }
        async move {
            let replies: Vec<_> = future::join_all(self.replies)
                .await
                .into_iter()
                .flatten()
                .collect();
            (!replies.is_empty()).then_some(Value::Array(replies))
        }
        .boxed()
    }
}

/// One request after its connection-local setup.
enum Request<'a, S> {
    /// The reply, which may still wait for a writer.
    Reply(BoxFuture<'a, Option<Value>>),
    /// A session to open before the frame continues.
    Open {
        id: Option<Value>,
        open: Opening<'a, S>,
    },
    /// A subscription to set up before any later request.
    Follow {
        id: Option<Value>,
        session: SessionId,
        follow: Following<'a, S>,
    },
}

/// A method's outcome after its connection-local setup.
enum Dispatched<'a, S> {
    Reply(PendingReply),
    Open(Opening<'a, S>),
    Follow(SessionId, Following<'a, S>),
}

impl<'a, E: WireEngine> Connection<'a, E> {
    /// Applies a frame's connection-local setup in order, up to the first
    /// request that opens a session or subscribes to one.
    pub(super) fn frame(&mut self, value: Value) -> Step<'a, E::Session> {
        let (batch, requests) = match value {
            Value::Array(batch) if !batch.is_empty() => (true, batch),
            other => (false, vec![other]),
        };
        self.proceed(Frame {
            batch,
            replies: Vec::new(),
            rest: requests.into_iter(),
        })
    }

    /// Attaches a session that finished opening, or a subscription that is
    /// ready, and continues its frame.
    pub(super) fn resume(&mut self, attached: Attached<'a, E::Session>) -> Step<'a, E::Session> {
        let Attached {
            id,
            outcome,
            mut frame,
        } = attached;
        let result = match outcome {
            Outcome::Opened(result) => result
                .map(|handle| {
                    let session = handle.id();
                    self.sessions.insert(session, handle);
                    json!(SessionRef { session })
                })
                .map_err(|e| rejected(&e)),
            Outcome::Followed(session, result) => result
                .map(|subscription| {
                    self.follow(session, subscription);
                    json!(SessionRef { session })
                })
                .map_err(|e| ErrorObjectOwned::owned(-32004, &e.message, Some(&e))),
        };
        frame
            .replies
            .push(future::ready(respond(id, result)).boxed());
        self.proceed(frame)
    }

    fn proceed(&mut self, mut frame: Frame<'a>) -> Step<'a, E::Session> {
        // Apply connection-local setup in batch order. Commands awaiting the
        // writer can then finish independently, even within one batch. An open
        // or a subscribe holds back the rest of its frame, which may name the
        // session it attaches.
        while let Some(item) = frame.rest.next() {
            match self.request(item) {
                Request::Reply(reply) => frame.replies.push(reply),
                Request::Open { id, open } => {
                    return Step::Open(
                        async move {
                            let outcome = Outcome::Opened(open.await);
                            Attached { id, outcome, frame }
                        }
                        .boxed(),
                    );
                }
                Request::Follow {
                    id,
                    session,
                    follow,
                } => {
                    return Step::Follow(
                        async move {
                            let outcome = Outcome::Followed(session, follow.await);
                            Attached { id, outcome, frame }
                        }
                        .boxed(),
                    );
                }
            }
        }
        Step::Reply(frame.finish())
    }

    fn request(&mut self, value: Value) -> Request<'a, E::Session> {
        let bad = || {
            Request::Reply(
                future::ready(Some(failure(
                    &Value::Null,
                    &standard(ErrorCode::InvalidRequest),
                )))
                .boxed(),
            )
        };
        let Value::Object(mut request) = value else {
            return bad();
        };
        let id = request.remove("id");
        if !matches!(
            &id,
            None | Some(Value::Null | Value::String(_) | Value::Number(_))
        ) || request.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        {
            return bad();
        }
        let Some(Value::String(method)) = request.remove("method") else {
            return bad();
        };
        let params = request.remove("params").unwrap_or_else(|| json!({}));
        let result = if params.is_array() || params.is_object() {
            self.dispatch(&method, params)
        } else {
            Err(invalid("params must be an object or array"))
        };
        match result {
            Ok(Dispatched::Open(open)) => Request::Open { id, open },
            Ok(Dispatched::Follow(session, follow)) => Request::Follow {
                id,
                session,
                follow,
            },
            Ok(Dispatched::Reply(pending)) => {
                Request::Reply(async move { respond(id, pending.await) }.boxed())
            }
            Err(error) => Request::Reply(future::ready(respond(id, Err(error))).boxed()),
        }
    }

    fn initialize(&mut self, params: Value) -> Reply {
        if self.initialized.is_some() {
            return Err(unavailable("connection is already initialized"));
        }
        let hello: Initialize = decode(params)?;
        if hello.version != VERSION {
            return Err(ErrorObjectOwned::owned(
                -32002,
                "Unsupported protocol version",
                Some(json!({"supported":[VERSION]})),
            ));
        }
        let mut capabilities = Vec::new();
        // `attachment_paths` only reports that `send_message` accepts
        // `attachment_path` input parts. It changes nothing on the connection.
        for (name, supported) in [
            (LIVE_PREVIEWS, true),
            (
                Interaction::Approvals.capability(),
                self.engine.interactive_approvals(),
            ),
            (ATTACHMENT_PATHS, true),
            (
                Interaction::Questions.capability(),
                self.engine.interactive_questions(),
            ),
        ] {
            if supported && hello.capabilities.iter().any(|cap| cap == name) {
                capabilities.push(name.to_owned());
            }
        }
        let commands = available_commands(&capabilities)
            .map(|method| method.name.to_owned())
            .collect();
        let reply = Initialized {
            version: VERSION,
            capabilities,
            commands,
        };
        let value = json!(reply);
        self.initialized = Some(reply);
        Ok(value)
    }

    fn dispatch(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Dispatched<'a, E::Session>, ErrorObjectOwned> {
        if method == INITIALIZE {
            return self
                .initialize(params)
                .map(|value| Dispatched::Reply(complete(value)));
        }
        let hello = self
            .initialized
            .as_ref()
            .ok_or_else(|| unavailable("initialize this connection first"))?;
        match method {
            SUBSCRIBE => {
                let sub: Subscribe = decode(params)?;
                let approvals = self.negotiated(Interaction::Approvals.capability());
                let follow = self.engine.subscribe(sub, approvals);
                return Ok(Dispatched::Follow(sub.session, follow));
            }
            UNSUBSCRIBE => {
                let target: SessionRef = decode(params)?;
                self.stop(target.session);
                return Ok(Dispatched::Reply(complete(json!(target))));
            }
            _ => {}
        }
        let descriptor = available_commands(&hello.capabilities)
            .find(|item| item.name == method)
            .ok_or_else(|| standard(ErrorCode::MethodNotFound))?;
        let Value::Object(mut fields) = params else {
            return Err(invalid("command needs named params"));
        };
        let id = fields
            .remove("command_id")
            .ok_or_else(|| invalid("missing command_id"))?;
        if fields.contains_key("type") {
            return Err(invalid("the method names the command type"));
        }
        fields.insert("type".into(), json!(descriptor.tag));
        let command = ClientCommand {
            id: decode(id)?,
            command: decode(Value::Object(fields))?,
        };
        match &command.command {
            Command::StartSession { .. } | Command::ResumeSession { .. } => {
                Ok(Dispatched::Open(self.engine.open(command)))
            }
            _ => {
                let id = command
                    .command
                    .session()
                    .ok_or_else(|| invalid("missing session"))?;
                let handle = self.sessions.get(&id).ok_or_else(|| {
                    rejected(&Rejection::new(
                        command.id.clone(),
                        Some(id),
                        ErrorInfo::new(
                            ErrorKind::UnknownSession,
                            "open the session on this connection first",
                        ),
                    ))
                })?;
                let slots = match command.command {
                    Command::AnswerApproval { .. }
                    | Command::AnswerQuestion { .. }
                    | Command::Interrupt { .. } => &self.steering,
                    _ => &self.submissions,
                };
                #[expect(
                    clippy::map_err_ignore,
                    reason = "nothing closes these semaphores, so the error can only be that no permit is left, as ServerIsBusy says"
                )]
                let permit = slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| standard(ErrorCode::ServerIsBusy))?;
                let handle = handle.clone();
                let mut reply = async move {
                    let _permit = permit;
                    handle.submit(command).await.map_err(|e| rejected(&e))?;
                    Ok(json!(SessionRef { session: id }))
                }
                .boxed();
                // Submit the command now, so that it keeps its place among the
                // session's commands. A batch can wait for a later request to
                // open a session, and other frames are read meanwhile.
                Ok(Dispatched::Reply(match reply.as_mut().now_or_never() {
                    Some(reply) => future::ready(reply).boxed(),
                    None => reply,
                }))
            }
        }
    }
}

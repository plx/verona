//! JSON-RPC framing-independent request dispatch (#286).

use futures::{
    FutureExt,
    future::{self, BoxFuture},
};
use jsonrpsee::types::{ErrorCode, ErrorObjectOwned, TwoPointZero};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{
    ANSWER, ANSWER_QUESTION, COMMANDS, Initialize, Initialized, SessionRef, Subscribe, VERSION,
    WireEngine, WireSession, connection::Connection,
};
use crate::{
    command::{ClientCommand, Command},
    event::{ErrorInfo, ErrorKind, Rejection},
};

type Reply = Result<Value, ErrorObjectOwned>;
type PendingReply = BoxFuture<'static, Reply>;
type Opening<'a, S> = BoxFuture<'a, Result<S, Rejection>>;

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
    Open(BoxFuture<'a, Opened<'a, S>>),
}

/// A finished open, with the remainder of the frame that waited for it.
pub(super) struct Opened<'a, S> {
    id: Option<Value>,
    result: Result<S, Rejection>,
    frame: Frame<'a>,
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
}

/// A method's outcome after its connection-local setup.
enum Dispatched<'a, S> {
    Reply(PendingReply),
    Open(Opening<'a, S>),
}

impl<'a, E: WireEngine> Connection<'a, E> {
    /// Applies a frame's connection-local setup in order, up to the first
    /// request that opens a session.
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

    /// Attaches a session that finished opening and continues its frame.
    pub(super) fn resume(&mut self, opened: Opened<'a, E::Session>) -> Step<'a, E::Session> {
        let Opened {
            id,
            result,
            mut frame,
        } = opened;
        let result = result
            .map(|handle| {
                let session = handle.id();
                self.sessions.insert(session, handle);
                json!(SessionRef { session })
            })
            .map_err(|e| rejected(&e));
        frame
            .replies
            .push(future::ready(respond(id, result)).boxed());
        self.proceed(frame)
    }

    fn proceed(&mut self, mut frame: Frame<'a>) -> Step<'a, E::Session> {
        // Apply connection-local setup in batch order. Commands awaiting the
        // writer can then finish independently, even within one batch. An open
        // holds back the rest of its frame, which may name the new session.
        while let Some(item) = frame.rest.next() {
            match self.request(item) {
                Request::Reply(reply) => frame.replies.push(reply),
                Request::Open { id, open } => {
                    return Step::Open(
                        async move {
                            let result = open.await;
                            Opened { id, result, frame }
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
        let mut commands: Vec<_> = COMMANDS.iter().map(|s| (*s).to_owned()).collect();
        // `attachment_paths` only reports that `send_message` accepts
        // `attachment_path` input parts. It changes nothing on the connection.
        for name in ["live_previews", "pending_approvals", "attachment_paths"] {
            if hello.capabilities.iter().any(|cap| cap == name)
                && (name != "pending_approvals" || self.engine.interactive_approvals())
            {
                capabilities.push(name.to_owned());
            }
        }
        if capabilities.iter().any(|c| c == "pending_approvals") {
            commands.push(ANSWER.to_owned());
        }
        if self.engine.interactive_questions()
            && hello
                .capabilities
                .iter()
                .any(|cap| cap == "structured_questions")
        {
            capabilities.push("structured_questions".into());
            commands.push(ANSWER_QUESTION.into());
        }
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
        if method == "initialize" {
            return self
                .initialize(params)
                .map(|value| Dispatched::Reply(complete(value)));
        }
        let hello = self
            .initialized
            .as_ref()
            .ok_or_else(|| unavailable("initialize this connection first"))?;
        match method {
            "session/subscribe" => {
                let sub: Subscribe = decode(params)?;
                self.follow(sub)?;
                return Ok(Dispatched::Reply(complete(json!(SessionRef {
                    session: sub.session
                }))));
            }
            "session/unsubscribe" => {
                let target: SessionRef = decode(params)?;
                self.stop(target.session);
                return Ok(Dispatched::Reply(complete(json!(target))));
            }
            _ if !hello.commands.iter().any(|name| name == method) => {
                return Err(standard(ErrorCode::MethodNotFound));
            }
            _ => {}
        }
        let Value::Object(mut fields) = params else {
            return Err(invalid("command needs named params"));
        };
        let id = fields
            .remove("command_id")
            .ok_or_else(|| invalid("missing command_id"))?;
        if fields.contains_key("type") {
            return Err(invalid("the method names the command type"));
        }
        fields.insert("type".into(), json!(method.trim_start_matches("session/")));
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
                let permit = slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| standard(ErrorCode::ServerIsBusy))?;
                let handle = handle.clone();
                Ok(Dispatched::Reply(
                    async move {
                        let _permit = permit;
                        handle.submit(command).await.map_err(|e| rejected(&e))?;
                        Ok(json!(SessionRef { session: id }))
                    }
                    .boxed(),
                ))
            }
        }
    }
}

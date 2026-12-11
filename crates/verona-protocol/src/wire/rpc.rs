//! JSON-RPC framing-independent request dispatch (#286).

use jsonrpsee::types::{ErrorCode, ErrorObjectOwned, TwoPointZero};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{
    Initialize, Initialized, SessionRef, Subscribe, VERSION, WireEngine, WireSession,
    connection::Connection,
};
use crate::{
    command::{ClientCommand, Command},
    event::{ErrorInfo, ErrorKind, Rejection},
};

type Reply = Result<Value, ErrorObjectOwned>;
const COMMANDS: &[&str] = &[
    "session/start_session",
    "session/resume_session",
    "session/send_message",
    "session/invoke_command",
    "session/set_control",
    "session/interrupt",
];
const ANSWER: &str = "session/answer_approval";

pub(super) fn failure(id: &Value, error: &ErrorObjectOwned) -> Value {
    json!({"jsonrpc":TwoPointZero, "id":id, "error":error})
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

impl<E: WireEngine> Connection<'_, E> {
    pub(super) async fn frame(&mut self, value: Value) -> Option<Value> {
        match value {
            Value::Array(batch) if !batch.is_empty() => {
                let mut replies = Vec::new();
                for item in batch {
                    if let Some(reply) = self.request(item).await {
                        replies.push(reply);
                    }
                }
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            other => self.request(other).await,
        }
    }

    async fn request(&mut self, value: Value) -> Option<Value> {
        let bad = || Some(failure(&Value::Null, &standard(ErrorCode::InvalidRequest)));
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
            self.dispatch(&method, params).await
        } else {
            Err(invalid("params must be an object or array"))
        };
        id.map(|id| match result {
            Ok(value) => json!({"jsonrpc":TwoPointZero, "id":id, "result":value}),
            Err(error) => failure(&id, &error),
        })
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
        for name in ["live_previews", "pending_approvals"] {
            if hello.capabilities.iter().any(|cap| cap == name)
                && (name != "pending_approvals" || self.engine.interactive_approvals())
            {
                capabilities.push(name.to_owned());
            }
        }
        if capabilities.iter().any(|c| c == "pending_approvals") {
            commands.push(ANSWER.to_owned());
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

    async fn dispatch(&mut self, method: &str, params: Value) -> Reply {
        if method == "initialize" {
            return self.initialize(params);
        }
        let hello = self
            .initialized
            .as_ref()
            .ok_or_else(|| unavailable("initialize this connection first"))?;
        match method {
            "session/subscribe" => {
                let sub: Subscribe = decode(params)?;
                self.follow(sub)?;
                return Ok(json!(SessionRef {
                    session: sub.session
                }));
            }
            "session/unsubscribe" => {
                let target: SessionRef = decode(params)?;
                self.stop(target.session);
                return Ok(json!(target));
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
        let session = match &command.command {
            Command::StartSession { .. } | Command::ResumeSession { .. } => {
                let handle = self.engine.open(command).map_err(|e| rejected(&e))?;
                let id = handle.id();
                self.sessions.insert(id, handle);
                id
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
                handle.submit(command).await.map_err(|e| rejected(&e))?;
                id
            }
        };
        Ok(json!(SessionRef { session }))
    }
}

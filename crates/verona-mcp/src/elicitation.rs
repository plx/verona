//! Stateless MCP tool continuations and interactive form answers (#247).
//!
//! Only a tool call with its own host advertises forms. A continuation is
//! another request on the original peer, never a callback or a new connection.

use std::sync::Arc;

use rmcp::{
    Peer, RoleClient,
    model::{
        CallToolRequest, CallToolRequestParams, CallToolResponse, CallToolResult,
        ClientCapabilities, ClientRequest, ElicitRequestParams, ElicitResult, ElicitationAction,
        ElicitationCapability, FormElicitationCapability, InputRequest, InputRequests,
        InputResponses, ProtocolVersion, RequestMetaObject, RequestParamsMeta, ServerResult,
    },
    service::{PeerRequestOptions, RequestHandle},
};
use serde_json::{Value, json};
use verona_tools::{context::ToolContext, result::ToolError};
use verona_tools_session::ask_user::{Answer, AnswerSource, Question, QuestionHost};

const MAX_ROUNDS: usize = 8;
const MAX_FORMS: usize = 16;

pub(super) async fn call(
    peer: &Peer<RoleClient>,
    ctx: &ToolContext,
    mut request: CallToolRequestParams,
) -> Result<CallToolResult, ToolError> {
    if let Some(parent) = ctx.traceparent() {
        request.set_traceparent(parent);
    }
    let modern = peer
        .peer_info()
        .is_some_and(|info| info.protocol_version == ProtocolVersion::V_2026_07_28);
    let host = ctx
        .environment_as::<Arc<dyn QuestionHost>>()
        .ok()
        .filter(|_| modern);
    let mut remaining = MAX_FORMS;
    for round in 0..=MAX_ROUNDS {
        ctx.check_cancelled()?;
        let response = if host.is_some() {
            interactive(peer, request.clone()).await?
        } else {
            peer.call_tool_once(request.clone())
                .await
                .map_err(crate::connection::request_failed)?
        };
        let input = match response {
            CallToolResponse::Complete(result) => return Ok(result),
            CallToolResponse::InputRequired(input) if modern => input,
            _ => return Err(ToolError::failed("unsupported MCP tool continuation")),
        };
        if round == MAX_ROUNDS {
            break;
        }
        // Replace both opaque fields on every round. Never parse requestState,
        // reuse answers or send a partial response set.
        request.request_state = input.request_state;
        request.input_responses = match input.input_requests {
            Some(requests) if !requests.is_empty() => {
                let host = host.ok_or_else(|| {
                    ToolError::failed("MCP input requires an interactive question client")
                })?;
                remaining = remaining
                    .checked_sub(requests.len())
                    .ok_or_else(|| ToolError::failed("MCP form limit exceeded"))?;
                Some(answers(host.as_ref(), ctx, requests).await?)
            }
            _ if request.request_state.is_some() => None,
            _ => return Err(ToolError::failed("empty MCP input request")),
        };
    }
    Err(ToolError::failed("MCP continuation limit exceeded"))
}

// The SDK's call_tool_once does not expose per-request capabilities. Keep
// cancellation on drop when using the lower-level request handle as well.
struct Pending(Option<RequestHandle<RoleClient>>);

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(call) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the caller is gone, and a server that cannot be told has ended the call too"
                )]
                let _ = call.cancel(Some("MCP tool stopped".into())).await;
            });
        }
    }
}

async fn interactive(
    peer: &Peer<RoleClient>,
    request: CallToolRequestParams,
) -> Result<CallToolResponse, ToolError> {
    let mut capabilities = ClientCapabilities::default();
    capabilities.elicitation =
        Some(ElicitationCapability::new().with_form(FormElicitationCapability::new()));
    let mut meta = RequestMetaObject::default();
    meta.set_client_capabilities(capabilities);
    let call = peer
        .send_request_with_option(
            ClientRequest::CallToolRequest(CallToolRequest::new(request)),
            PeerRequestOptions::no_options().with_meta(meta),
        )
        .await
        .map_err(crate::connection::request_failed)?;
    let mut pending = Pending(None);
    let call = pending.0.insert(call);
    let result = (&mut call.rx).await;
    pending.0 = None;
    #[expect(
        clippy::map_err_ignore,
        reason = "the reply fails only when its sender is gone, which the message says"
    )]
    let result = result
        .map_err(|_| ToolError::failed("MCP tool connection closed"))?
        .map_err(crate::connection::request_failed)?;
    match result {
        ServerResult::CallToolResult(result) => Ok(CallToolResponse::Complete(result)),
        ServerResult::InputRequiredResult(input) => Ok(CallToolResponse::InputRequired(input)),
        // The SDK can decode a successful reply without content as an ack.
        ServerResult::EmptyResult(_) | ServerResult::TaskAckResult(_) => {
            Ok(CallToolResponse::Complete(CallToolResult::default()))
        }
        ServerResult::CustomResult(result)
            if result.0.as_object().is_some_and(|object| {
                object.len() == 1 && object.get("_meta").is_some_and(Value::is_object)
            }) =>
        {
            Ok(CallToolResponse::Complete(CallToolResult::default()))
        }
        _ => Err(ToolError::failed("unsupported MCP tool response")),
    }
}

async fn answers(
    host: &dyn QuestionHost,
    ctx: &ToolContext,
    requests: InputRequests,
) -> Result<InputResponses, ToolError> {
    // Validate the batch before asking the person for any of it.
    let forms = requests
        .into_iter()
        .map(|(id, request)| Form::parse(request).map(|form| (id, form)))
        .collect::<Result<Vec<_>, _>>()?;
    let mut responses = InputResponses::new();
    for (id, form) in forms {
        ctx.check_cancelled()?;
        let form = Arc::new(form);
        let validator = Arc::clone(&form);
        let (answer, source) = host
            .ask_checked(
                ctx.operation_id(),
                &form.question,
                Arc::new(move |answer| validator.response(answer).map(drop)),
            )
            .await?;
        if source != AnswerSource::Client {
            return Err(ToolError::failed(
                "MCP forms require an explicit user answer",
            ));
        }
        let result = form.response(&answer)?;
        responses.insert(id, serde_json::to_value(result).map_err(crate::failed)?);
    }
    Ok(responses)
}

struct Form {
    question: Question,
    validator: jsonschema::Validator,
    choices: Vec<Value>,
    single: Option<(String, bool)>,
}

fn invalid() -> ToolError {
    ToolError::failed("invalid or unsupported MCP input form")
}

impl Form {
    fn parse(request: InputRequest) -> Result<Self, ToolError> {
        let InputRequest::Elicitation(request) = request else {
            return Err(invalid());
        };
        let ElicitRequestParams::FormElicitationParams {
            message,
            requested_schema,
            ..
        } = request.params
        else {
            return Err(invalid());
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "a schema that was read from JSON always serializes"
        )]
        let mut schema = serde_json::to_value(requested_schema).map_err(|_| invalid())?;
        // No undeclared fields, coercion or defaults. The SDK's typed schema
        // permits only primitive fields and enumerated string lists.
        schema["additionalProperties"] = json!(false);
        let properties = schema["properties"].as_object().ok_or_else(invalid)?;
        let mut choices = Vec::new();
        let mut single = None;
        let instruction = match (properties.len(), properties.iter().next()) {
            (0, _) => {
                choices.push(json!({}));
                "Send an empty form to confirm."
            }
            (1, Some((key, field))) => {
                let string = field["type"] == "string";
                single = Some((key.clone(), string));
                if field["type"] == "boolean" {
                    choices = vec![json!({key:true}), json!({key:false})];
                } else if let Some(values) = field["enum"].as_array()
                    && values.len() <= 2
                {
                    choices = values.iter().map(|v| json!({key:v})).collect();
                }
                if string {
                    "Enter the field value as plain text."
                } else {
                    "Enter the field value as JSON."
                }
            }
            _ => "Enter the form as a JSON object.",
        };
        let mut options = vec!["Decline".to_owned(), "Cancel".to_owned()];
        options.extend(choices.iter().map(|value| format!("Send {value}")));
        let prompt = format!(
            "Untrusted server message {}\nRequested fields {schema}\n{instruction}",
            Value::String(message)
        );
        #[expect(
            clippy::map_err_ignore,
            reason = "the error tells a model how to write a question, but the server wrote this form"
        )]
        let question = Question::parse(json!({
            "question":prompt, "options":options, "allow_free_text":!properties.is_empty()
        }))
        .map_err(|_| invalid())?;
        #[expect(
            clippy::map_err_ignore,
            reason = "the validator's error can quote the schema, which is text of the server"
        )]
        let validator = jsonschema::options()
            .should_validate_formats(true)
            .build(&schema)
            .map_err(|_| invalid())?;
        Ok(Self {
            question,
            validator,
            choices,
            single,
        })
    }

    fn response(&self, answer: &Answer) -> Result<ElicitResult, ToolError> {
        self.question.resolve(answer)?;
        let invalid_answer = || ToolError::failed("answer does not match the MCP input form");
        let content = match answer {
            Answer::Option { number: 1 } => {
                return Ok(ElicitResult::new(ElicitationAction::Decline));
            }
            Answer::Option { number: 2 } => {
                return Ok(ElicitResult::new(ElicitationAction::Cancel));
            }
            Answer::Option { number } => self.choices[usize::from(*number) - 3].clone(),
            Answer::Text { text } => match &self.single {
                Some((key, true)) => json!({key:text}),
                Some((key, false)) => {
                    #[expect(
                        clippy::map_err_ignore,
                        reason = "the message covers each answer that does not fit the form, and the form asks for JSON"
                    )]
                    let value: Value = serde_json::from_str(text).map_err(|_| invalid_answer())?;
                    json!({key:value})
                }
                #[expect(
                    clippy::map_err_ignore,
                    reason = "the message covers each answer that does not fit the form, and the form asks for JSON"
                )]
                None => serde_json::from_str(text).map_err(|_| invalid_answer())?,
            },
        };
        if !self.validator.is_valid(&content) {
            return Err(invalid_answer());
        }
        Ok(ElicitResult::new(ElicitationAction::Accept).with_content(content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn form(properties: &Value, required: &str) -> Form {
        let input = serde_json::from_value(json!({
            "method":"elicitation/create",
            "params":{"message":"Confirm", "mode":"form",
                "requestedSchema":{"type":"object","properties":properties,"required":[required]}}
        }))
        .expect("MCP form");
        Form::parse(input).expect("supported form")
    }

    fn text(value: &str) -> Answer {
        Answer::Text {
            text: value.to_owned(),
        }
    }

    #[test]
    fn no_defaults_or_hidden_fields_and_every_answer_is_validated() {
        let contact = form(
            &json!({"email":{"type":"string","format":"email","default":"unused@example.org"},
            "quantity":{"type":"integer","minimum":1}}),
            "email",
        );
        for invalid in [
            "{}",
            r#"{"email":"x"}"#,
            r#"{"email":"a@example.org","quantity":0}"#,
            r#"{"email":"a@example.org","quantity":"3"}"#,
            r#"{"email":"a@example.org","extra":true}"#,
        ] {
            assert!(contact.response(&text(invalid)).is_err());
        }
        let content = json!({"email":"a@example.org"});
        assert_eq!(
            contact
                .response(&text(&content.to_string()))
                .expect("valid contact")
                .content,
            Some(content)
        );
        let choice = form(
            &json!({"city":{"type":"string","enum":["London","Verona"]}}),
            "city",
        );
        assert!(choice.response(&text("Rome")).is_err());
        assert_eq!(
            choice
                .response(&Answer::Option { number: 4 })
                .expect("city")
                .content,
            Some(json!({"city":"Verona"}))
        );
    }

    proptest! {
        #[test]
        fn only_in_range_integers_are_sent(value in -50_i32..100){
            let count = form(&json!({"count":{"type":"integer","minimum":0,"maximum":42}}), "count");
            let result=count.response(&text(&value.to_string()));
            prop_assert_eq!(result.is_ok(),(0..=42).contains(&value));
            if let Ok(result)=result {
                prop_assert_eq!(result.content,Some(json!({"count":value})));
            }
        }
    }
}

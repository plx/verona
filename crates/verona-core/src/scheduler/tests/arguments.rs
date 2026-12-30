//! Tool arguments are checked against the presented schema before dispatch (#796).

mod native;

use std::collections::BTreeMap;

use verona_catalog::family::ModelFamily;
use verona_hooks::{Handler, HandlerError, Outcome, Point, Registry, Request};
use verona_tools::tool::ToolVariant;

use super::*;

const NOTE: &str = "Verona repaired the tool arguments before running the tool:\n\
                    - arguments.options: parsed the string as JSON";

/// A tool that records the arguments it receives. Its default schema needs
/// an `options` object. With `variant`, it also presents a `claude` variant
/// that needs a `text` string instead.
#[derive(Default)]
struct Configure {
    name: Option<&'static str>,
    calls: Mutex<Vec<Value>>,
    schema: Option<Value>,
    variant: bool,
}

impl Configure {
    fn with_schema(schema: Value) -> Self {
        Self {
            schema: Some(schema),
            ..Self::default()
        }
    }

    fn with_variant() -> Self {
        Self {
            variant: true,
            ..Self::default()
        }
    }

    fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl Tool for Configure {
    fn name(&self) -> &'static str {
        self.name.unwrap_or("configure")
    }
    fn description(&self) -> &'static str {
        "Record a configuration."
    }
    fn input_schema(&self) -> Value {
        self.schema.clone().unwrap_or_else(|| {
            json!({
                "type": "object",
                "properties": {
                    "options": {
                        "type": "object",
                        "properties": {"depth": {"type": "integer"}},
                        "required": ["depth"]
                    }
                },
                "required": ["options"]
            })
        })
    }
    fn variants(&self) -> BTreeMap<ModelFamily, ToolVariant> {
        if !self.variant {
            return BTreeMap::new();
        }
        BTreeMap::from([(
            "claude".parse().unwrap(),
            ToolVariant {
                description: "Record a configuration as text.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                    "additionalProperties": false
                }),
            },
        )])
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, _: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        self.calls.lock().unwrap().push(args);
        Ok(ToolResult::text("configured"))
    }
}

fn request(agent: &AgentLoop, id: OperationId) -> Value {
    let op = agent.session().state().operations.get(id).unwrap();
    crate::controls::read_object(agent.session(), op.request_ref).unwrap()
}

#[tokio::test]
async fn stringified_object_runs_parsed_and_the_model_reads_the_repair() {
    let tool = Arc::new(Configure::default());
    let script = Script::new()
        .turn(Turn::new().tool_call("a", "configure", json!({"options": "{\"depth\": 2}"})))
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("a"))
                .expect(RequestMatcher::contains_text(NOTE))
                .expect(RequestMatcher::contains_text("configured"))
                .text("done"),
        );
    let provider = Arc::new(ScriptedProvider::new(script));
    let (session, mut setup) = loop_fixture(
        Script::new(),
        vec![Arc::<Configure>::clone(&tool)],
        None,
        RequestPreamble::assemble,
    );
    setup.adapter = Arc::<ScriptedProvider>::clone(&provider);
    let mut agent = AgentLoop::start(session, setup).unwrap();
    agent
        .submit(&Item::text(Role::User, "Configure it."))
        .unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(tool.calls(), [json!({"options": {"depth": 2}})]);

    // The request records the arguments that ran and where they were
    // repaired, without the values the model sent.
    let request = request(&agent, outcome.operations[0]);
    assert_eq!(request["arguments"], json!({"options": {"depth": 2}}));
    let authorization = &request["authorization"];
    assert_eq!(
        authorization["argument_repairs"],
        json!([{"pointer": "/options", "kind": "parsed_json_string"}])
    );
    assert!(authorization.get("argument_validation_skipped").is_none());
    assert!(!authorization.to_string().contains("depth"));
    // Every reader of the request parses it as the call block.
    let call: ToolCallBlock = serde_json::from_value(request).unwrap();
    assert_eq!(call.arguments, json!({"options": {"depth": 2}}));

    // The receipt keeps the tool's own result. The model reads the note
    // ahead of the tool's output, after the notice every tool result has.
    let receipt = recorded(&agent, outcome.operations[0]);
    assert_eq!(
        receipt["content"],
        json!([{"type": "text", "text": "configured"}])
    );
    let requests = provider.canonical_requests();
    let result = requests[1]
        .items
        .iter()
        .flat_map(|item| &item.item.content)
        .find_map(|block| match block {
            verona_content::block::ContentBlock::ToolResult(result) => Some(result),
            _ => None,
        })
        .unwrap();
    let texts: Vec<_> = result
        .content
        .iter()
        .map(|block| match block {
            verona_content::block::ContentBlock::Text(text) => text.text.as_str(),
            _ => "",
        })
        .collect();
    assert_eq!(
        texts,
        [
            verona_permissions::provenance::TOOL_NOTICE,
            NOTE,
            "configured"
        ]
    );
    assert!(!result.is_error);
}

#[tokio::test]
async fn missing_required_property_is_refused_without_running_the_tool() {
    let tool = Arc::new(Configure::default());
    let errors = "The tool arguments do not match the tool's input schema:\n\
                  - arguments: missing required property \"options\"";
    let script = Script::new()
        .turn(Turn::new().tool_call("a", "configure", json!({"depth": 2})))
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("a"))
                .expect(RequestMatcher::contains_text(errors))
                .text("done"),
        );
    let mut agent = agent(script, vec![Arc::<Configure>::clone(&tool)], None);
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(tool.calls(), Vec::<Value>::new());
    let result = recorded(&agent, outcome.operations[0]);
    assert_eq!(result["is_error"], true);
    assert_eq!(result["denial"], errors);
    let state = agent.session().state();
    let op = state.operations.get(outcome.operations[0]).unwrap();
    assert_eq!(op.state, OperationState::Failed);
    // A refused call never started.
    let started = agent
        .session
        .env()
        .journal
        .read_events(&agent.session.id(), Seq::ZERO)
        .unwrap()
        .iter()
        .any(|row| row.kind.as_str() == "operation.started");
    assert!(!started);
    let request = request(&agent, outcome.operations[0]);
    assert_eq!(request["arguments"], json!({"depth": 2}));
    assert!(request["authorization"].get("argument_repairs").is_none());
}

/// Replaces call `a`'s arguments with a shape the schema rejects and call
/// `b`'s with one it accepts.
struct Rewrite;

#[async_trait]
impl Handler for Rewrite {
    async fn run(&self, request: &Request) -> Result<Outcome, HandlerError> {
        let verona_hooks::Event::BeforeTool { call, .. } = &request.event else {
            return Ok(Outcome::Continue {});
        };
        let options = if call.id.as_str() == "a" {
            json!("deep")
        } else {
            json!({"depth": 7})
        };
        Ok(Outcome::ModifyInput {
            input: serde_json::Map::from_iter([("options".to_owned(), options)]),
        })
    }
}

#[tokio::test]
async fn hook_rewrite_into_an_invalid_shape_is_refused_and_names_the_hook() {
    let tool = Arc::new(Configure::default());
    let refusal = "Hook rewrite changed the tool arguments. \
                   The tool arguments do not match the tool's input schema:\n\
                   - arguments.options: expected object, got string \"deep\"";
    let script = Script::new()
        .turn(
            Turn::new()
                .tool_call("a", "configure", json!({"options": {"depth": 1}}))
                .tool_call("b", "configure", json!({"options": {"depth": 2}})),
        )
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("b"))
                .expect(RequestMatcher::contains_text(refusal))
                .text("done"),
        );
    let mut agent = agent(script, vec![Arc::<Configure>::clone(&tool)], None);
    let mut hooks = Registry::default();
    hooks
        .register(Point::BeforeTool, "rewrite", Arc::new(Rewrite))
        .unwrap();
    agent.install_hooks(hooks).await.unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    // Only the valid rewrite ran, with the hook's arguments.
    assert_eq!(tool.calls(), [json!({"options": {"depth": 7}})]);
    let tools: Vec<_> = outcome
        .operations
        .iter()
        .map(|&id| request(&agent, id))
        .filter(|request| request.get("authorization").is_some())
        .collect();
    assert_eq!(tools[0]["arguments"], json!({"options": "deep"}));
    assert_eq!(tools[0]["authorization"]["denial"], refusal);
    assert_eq!(tools[1]["arguments"], json!({"options": {"depth": 7}}));
}

#[tokio::test]
async fn a_family_variant_is_checked_against_the_schema_it_presented() {
    let tool = Arc::new(Configure::with_variant());
    let script = Script::new()
        .turn(
            Turn::new()
                .tool_call("a", "configure", json!({"text": "deep"}))
                .tool_call("b", "configure", json!({"options": {"depth": 2}})),
        )
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("b"))
                .expect(RequestMatcher::contains_text(
                    "- arguments: missing required property \"text\"",
                ))
                .text("done"),
        );
    let (session, mut setup) = loop_fixture(
        script,
        vec![Arc::<Configure>::clone(&tool)],
        None,
        RequestPreamble::assemble,
    );
    setup.config = LoopConfig::new(ModelConfig::new("claude-sonnet-4-6"));
    let mut agent = AgentLoop::start(session, setup).unwrap();
    agent
        .submit(&Item::text(Role::User, "Configure it."))
        .unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    // The variant's shape ran; the default shape was refused.
    assert_eq!(tool.calls(), [json!({"text": "deep"})]);
    assert!(
        recorded(&agent, outcome.operations[0])
            .get("denial")
            .is_none()
    );
    assert_eq!(recorded(&agent, outcome.operations[1])["is_error"], true);
}

#[tokio::test]
async fn an_mcp_schema_that_does_not_compile_leaves_the_call_unchecked() {
    let tool = Arc::new(Configure::with_schema(json!({
        "type": "object",
        "properties": {"options": {"$ref": "#/$defs/missing"}}
    })));
    let name = "mcp__demo__configure";
    let script = Script::new()
        .turn(Turn::new().tool_call("a", name, json!({"options": "{\"depth\": 2}"})))
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("a"))
                .expect(RequestMatcher::contains_text("configured"))
                .text("done"),
        );
    let mut registry = ToolRegistry::new();
    registry
        .register(
            ToolOrigin::mcp("demo".parse().unwrap()),
            Arc::<Configure>::clone(&tool),
        )
        .unwrap();
    let (session, mut setup) = loop_fixture(script, Vec::new(), None, RequestPreamble::assemble);
    setup.preamble = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &registry);
    setup.tools = Arc::new(registry);
    let mut agent = AgentLoop::start(session, setup).unwrap();
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    agent
        .submit(&Item::text(Role::User, "Configure it."))
        .unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    // The arguments reach the tool exactly as the model sent them.
    assert_eq!(tool.calls(), [json!({"options": "{\"depth\": 2}"})]);
    let authorization = &request(&agent, outcome.operations[0])["authorization"];
    let skipped = authorization["argument_validation_skipped"]
        .as_str()
        .unwrap();
    assert!(
        skipped.starts_with("unresolvable reference in tool schema"),
        "{skipped}"
    );
    assert!(authorization.get("argument_repairs").is_none());
}

/// A request object as the scheduler wrote it before arguments were
/// checked. Its readers parse the flattened call, or the shadow export's view
/// of the call and authorization.
const LEGACY_REQUEST: &str = concat!(
    r#"{"id":"a","name":"probe","arguments":{"label":"plain"},"#,
    r#""authorization":{"decision":{"effect":"allow","reason":"read-only-tool","#,
    r#""tool":"probe","mode":"default","requested_mode":"default"},"#,
    r#""control_revision":{"session_id":"ses_01a27ec19fe973b1b7cda61ad6689cb0","#,
    r#""event_id":"evt_01a27ec19fed7567874abdae561b410e"}}}"#,
);

#[test]
fn request_objects_written_before_and_after_argument_checks_decode() {
    let legacy: ToolCallBlock = serde_json::from_str(LEGACY_REQUEST).unwrap();
    assert_eq!(
        legacy,
        ToolCallBlock::new("a", "probe", json!({"label": "plain"}))
    );
    let mut current: Value = serde_json::from_str(LEGACY_REQUEST).unwrap();
    current["authorization"]["argument_repairs"] =
        json!([{"pointer": "/label", "kind": "number_from_string"}]);
    current["authorization"]["argument_validation_skipped"] = json!("invalid tool schema: x");
    let current: ToolCallBlock = serde_json::from_value(current).unwrap();
    assert_eq!(current, legacy);
}

#[tokio::test]
async fn a_valid_call_writes_the_same_request_bytes_as_before() {
    let trace = Arc::new(Timeline::default());
    let mut agent = agent(
        two_turns(
            Turn::new().tool_call("a", "probe", json!({"label": "plain"})),
            "a",
        ),
        probes(&trace),
        None,
    );
    let outcome = agent.run().await.unwrap();
    let op = agent
        .session()
        .state()
        .operations
        .get(outcome.operations[0])
        .unwrap();
    let bytes = agent
        .session()
        .store()
        .get(op.request_ref.as_digest())
        .unwrap()
        .bytes;
    let written = String::from_utf8(bytes).unwrap();
    // Only the session's own identifiers differ from the legacy object.
    let revision: EventRef = serde_json::from_value(
        serde_json::from_str::<Value>(&written).unwrap()["authorization"]["control_revision"]
            .clone(),
    )
    .unwrap();
    let expected = LEGACY_REQUEST
        .replace(
            "ses_01a27ec19fe973b1b7cda61ad6689cb0",
            &revision.session_id.to_string(),
        )
        .replace(
            "evt_01a27ec19fed7567874abdae561b410e",
            &revision.event_id.to_string(),
        );
    assert_eq!(written, expected);
}

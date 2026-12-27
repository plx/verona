//! Mode visibility over real provider requests and session transitions (#1593).

use std::{num::NonZeroUsize, sync::Mutex};

use super::*;
use crate::{
    r#loop::{AgentLoop, LoopConfig, LoopSetup},
    prepare::{ModelConfig, NativeInputError, RequestPreamble},
    session::{EventDraft, Session, SessionEnv},
};
use verona_content::item::{Item, Role};
use verona_context::tool_catalog::ToolReceipt;
use verona_model::{
    apply::Payload,
    control::{ApprovalMode, ControlChange, DecisionKind},
    refs::ActorRef,
};
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_prompt::system::SystemPrompt;
use verona_provider::{
    adapter::{Credentials, ProviderAdapter},
    request::{CanonicalRequest, ToolChoice, ToolSpec},
};
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_testkit::scripted::{Script, ScriptedProvider, Turn};
use verona_tools::schema::SchemaSubset;

#[derive(Default)]
struct Reader(Mutex<Vec<String>>);

#[async_trait]
impl NativeTool for Reader {
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }

    async fn call(
        &self,
        mode: &NativeMode,
        _: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        let path = args["path"].as_str().unwrap();
        self.0
            .lock()
            .unwrap()
            .push(format!("{} {path}", mode.qualified()));
        let value = if mode.is_default() {
            json!(path)
        } else {
            json!([path])
        };
        Ok(ToolResult::text(path).with_structured(value))
    }
}

fn registered(packages: &FrozenPackages, reader: &Arc<Reader>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    packages
        .register_tool(
            &SchemaCache::new(),
            &mut registry,
            ToolBinding {
                alias: alias(),
                origin: ToolOrigin::Builtin,
                default: FamilyDefault::Register,
                views: &views(packages, RECORDS),
            },
            Arc::<Reader>::clone(reader),
        )
        .unwrap();
    registry
}

pub(crate) fn bind(
    packages: &FrozenPackages,
    registry: &ToolRegistry,
    session: &Session,
) -> RequestPreamble {
    let mut preamble = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, registry);
    preamble.pin_packages(session.store(), packages).unwrap();
    for mode in registry.iter().filter_map(|t| t.native_mode()) {
        preamble = preamble
            .with_native_mode(mode, &SchemaSubset::full("fixture"))
            .unwrap();
    }
    preamble
}

fn new_session() -> Session {
    Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap()
}

struct Run {
    agent: AgentLoop,
    provider: Arc<ScriptedProvider>,
    reader: Arc<Reader>,
}

impl Run {
    fn start() -> Self {
        Self::with_declaration(TOOL)
    }

    fn with_declaration(declaration: &str) -> Self {
        Self::configured(declaration, ToolChoice::Auto, std::convert::identity)
    }

    fn configured(
        declaration: &str,
        choice: ToolChoice,
        prepare: impl FnOnce(RequestPreamble) -> RequestPreamble,
    ) -> Self {
        let mut session = new_session();
        session
            .commit(vec![EventDraft::new(
                session.next_id(),
                ActorRef::User,
                Payload::ControlChanged(ControlChange::ApprovalMode {
                    decision: DecisionKind::LifecycleProposal,
                    mode: ApprovalMode::AcceptAll,
                }),
            )])
            .unwrap();
        let provider = Arc::new(ScriptedProvider::new(Script::new()));
        let reader = Arc::new(Reader::default());
        let capture = frozen(declaration);
        let registry = registered(&capture, &reader);
        let preamble = prepare(bind(&capture, &registry, &session));
        let mut model = ModelConfig::new("scripted");
        model.tool_choice = choice;
        let setup = LoopSetup {
            adapter: Arc::<ScriptedProvider>::clone(&provider),
            credentials: Credentials::None,
            preamble,
            tools: Arc::new(registry),
            environment: None,
            config: LoopConfig::new(model).with_max_iterations(NonZeroUsize::MIN),
        }
        .with_scope_tools()
        .unwrap();
        let mut agent = AgentLoop::start(session, setup).unwrap();
        for name in ["scope_enter", "scope_finish", "scope_fold", "scope_rewind"] {
            agent
                .scheduler
                .rules
                .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
        }
        agent
            .submit(&Item::text(Role::User, "Review files."))
            .unwrap();
        Self {
            agent,
            provider,
            reader,
        }
    }

    async fn turn(&mut self, turn: Turn) -> Vec<Value> {
        self.provider.push(turn);
        let outcome = self.agent.run().await.unwrap();
        self.provider.assert_finished();
        let session = self.agent.session();
        outcome
            .operations
            .into_iter()
            .map(|id| {
                let op = session.state().operations.get(id).unwrap();
                crate::controls::read_object(session, op.result_ref.unwrap()).unwrap()
            })
            .collect()
    }

    fn receipt(&self) -> ToolReceipt {
        let session = self.agent.session();
        let invocation = session
            .state()
            .invocations
            .records()
            .max_by_key(|r| r.input.observed_through_seq)
            .unwrap();
        ToolReceipt::read(session.store(), invocation).unwrap()
    }
}

fn search(id: &str, query: &str) -> Turn {
    Turn::new().tool_call(id, "tool_search", json!({"query":query}))
}

fn direct(id: &str) -> Turn {
    Turn::new().tool_call(id, "read_matches", json!({"path":id}))
}

fn loaded(request: &CanonicalRequest) -> Vec<&str> {
    request
        .items
        .iter()
        .filter_map(|i| i.tool_load.as_ref().map(|load| load.name.as_str()))
        .collect()
}

#[tokio::test]
async fn older_modes_keep_their_spelling_and_load_bytes_only_in_the_original_format() {
    use verona_model::{capability, id::ObjectRef};
    use verona_provider::request::ToolLoad;

    let mut current = None;
    let mut run = Run::configured(TOOL, ToolChoice::Auto, |bound| {
        // Before #1593 each native input stored the ModeIdentity directly.
        let mut saved = serde_json::to_value(&bound).unwrap();
        for (name, mode) in bound.modes() {
            saved["native_inputs"][name]["mode"] = json!(mode.identity());
        }
        let previous: RequestPreamble = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(serde_json::to_value(&previous).unwrap(), saved);
        for (name, mode) in previous.modes() {
            assert_eq!(mode.spelling(name), name);
            assert_eq!(
                serde_json::to_vec(mode).unwrap(),
                serde_json::to_vec(mode.identity()).unwrap()
            );
        }
        current = Some(bound);
        previous
    });
    run.turn(search("find", "read.matches")).await;
    let s = run.agent.session();
    let active = capability::active(s.state().context.head().unwrap());
    assert_eq!(active.len(), 1);
    let reference = *active.first().unwrap();
    let load: ToolLoad = crate::controls::read_object(s, reference).unwrap();
    assert_eq!(
        reference,
        ObjectRef::of(&serde_json::to_vec(&load).unwrap())
    );
    let current = current.unwrap();
    // Even a bare default with no punctuation gets an explicit binding.
    assert!(
        current
            .modes()
            .all(|(_, mode)| mode.load_identity() == Some(mode.identity()))
    );
    assert!(current.matches_load(&load));
    assert!(!current.bound_load(&load, reference).unwrap());

    run.turn(Turn::new().tool_call("old", "read.matches", json!({"path":"saved"})))
        .await;
    let requests = run.provider.canonical_requests();
    assert!(
        !requests[0]
            .preamble
            .system
            .iter()
            .any(|block| block.text.contains("Search for read.matches:"))
    );
    assert_eq!(loaded(&requests[1]), ["read.matches"]);
    assert_eq!(*run.reader.0.lock().unwrap(), ["read.matches saved"]);
    let modes = run.receipt().modes.unwrap();
    assert!(modes.contains_key(&ToolName::from("read.matches")));
    assert!(!modes.contains_key(&ToolName::from("read_matches")));
}

#[tokio::test]
async fn a_carried_mode_load_cannot_expose_an_ordinary_replacement() {
    use crate::prepare::{RequestView, select};
    use crate::scope_tools::materialize::StoreMaterializer;
    use verona_model::{capability, id::ObjectRef};
    use verona_provider::request::ToolLoad;

    let declaration = TOOL.replace(
        "default: {input: default, output: default}",
        "default: {input: default, output: default, exposure: deferred}",
    );
    let mut run = Run::with_declaration(&declaration);
    run.turn(search("find", "read")).await;
    let s = run.agent.session();
    let path = s.state().context.head().unwrap();
    let reference = *capability::active(path).first().unwrap();
    let load: ToolLoad = crate::controls::read_object(s, reference).unwrap();
    let original = &run.agent.setup.preamble;
    let mut replacement = original.clone();
    // A rebuild may copy the capability. Keep the public definition
    // identical and change only the owner of the deferred default.
    assert!(replacement.native_inputs.remove("read").is_some());
    assert!(replacement.matches_load(&load));
    assert!(original.bound_load(&load, reference).unwrap());
    assert!(!replacement.bound_load(&load, reference).unwrap());
    let ordinary = ObjectRef::of(&serde_json::to_vec(&load).unwrap());
    assert!(replacement.bound_load(&load, ordinary).unwrap());
    assert!(!original.bound_load(&load, ordinary).unwrap());

    let request = |preamble: &RequestPreamble| {
        let mut epoch = s.epoch().unwrap().clone();
        epoch.preamble_ref = preamble.object_ref().unwrap();
        let view = RequestView {
            session_id: s.id(),
            epoch: &epoch,
            preamble,
            path,
            config: &ModelConfig::new("scripted"),
        };
        select(
            &view,
            &StoreMaterializer::new(s.store()).with_state(s.state()),
        )
        .unwrap()
        .request
    };
    assert_eq!(loaded(&request(original)), ["read"]);
    assert_eq!(loaded(&request(&replacement)), Vec::<&str>::new());
}

#[tokio::test]
async fn a_long_description_keeps_the_search_name_and_an_exact_receipt() {
    for len in [64, 65, verona_tools::registry::MAX_NAME_BYTES] {
        let suffix = "x".repeat(len - "read.".len());
        let logical = format!("read.{suffix}");
        let wire = if len == 64 {
            format!("read_{suffix}")
        } else {
            Blake3Digest::of(logical.as_bytes()).to_hex()
        };
        let description = "é".repeat(600);
        let declaration = TOOL.replace(
            "ranges: {input:",
            &format!("{suffix}: {{description: {description}, input:"),
        );
        let mut run = Run::with_declaration(&declaration);
        run.turn(search("find", &logical)).await;
        let first = &run.provider.canonical_requests()[0];
        let hint = format!("Search for {logical}");
        assert!(first.preamble.system.iter().any(|block| {
            block.text.lines().any(|line| line == hint) && !block.text.contains('é')
        }));
        assert_eq!(loaded(first), Vec::<&str>::new());
        run.turn(Turn::new().tool_call("invoke", wire.as_str(), json!({"path":"hit"})))
            .await;
        assert_eq!(
            loaded(&run.provider.canonical_requests()[1]),
            [wire.as_str()]
        );
        assert_eq!(*run.reader.0.lock().unwrap(), [format!("{logical} hit")]);
        let modes = run.receipt().modes.unwrap();
        let binding = &modes[&ToolName::from(wire)];
        assert_eq!(binding.qualified.as_str(), logical);
        assert_eq!(binding.identity.mode.as_str(), suffix);
    }
}

#[tokio::test]
async fn only_an_exact_provider_spelling_in_the_generating_request_can_dispatch() {
    let mut run = Run::start();
    let results = run
        .turn(
            search("find", "read.matches")
                .tool_call("early", "read_matches", json!({"path":"early"}))
                .tool_call(
                    "early2",
                    "call_tool",
                    json!({"name":"read_matches","arguments":{"path":"early2"}}),
                ),
        )
        .await;
    assert_eq!(results.len(), 3);
    assert_eq!(results.iter().filter(|r| r["is_error"] == true).count(), 2);
    let first = &run.provider.canonical_requests()[0];
    assert_eq!(loaded(first), Vec::<&str>::new());
    assert!(
        first
            .preamble
            .system
            .iter()
            .any(|block| block.text.contains("read.matches"))
    );
    let read = first
        .preamble
        .tools
        .iter()
        .find(|def| def.spec.name() == "read")
        .unwrap();
    let ToolSpec::Function { input_schema, .. } = &read.spec else {
        panic!("expected compact default")
    };
    assert_eq!(input_schema, &serde_json::from_str::<Value>(ARGS).unwrap());
    assert!(
        first
            .preamble
            .tools
            .iter()
            .all(|d| d.spec.name() != "read_matches")
    );
    assert_eq!(run.receipt().modes.unwrap().len(), 1);
    let attempts = run
        .turn(
            direct("direct")
                .tool_call("raw", "read.matches", json!({"path":"raw"}))
                .tool_call("hidden", "read_ranges", json!({"path":"hidden"}))
                .tool_call(
                    "wrong",
                    "read_matches",
                    json!({"path":"wrong","before":"1"}),
                )
                .tool_call(
                    "fallback",
                    "call_tool",
                    json!({"name":"read_matches","arguments":{"path":"fallback","before":2}}),
                ),
        )
        .await;
    assert_eq!(
        attempts.iter().filter(|r| r["is_error"] == true).count(),
        3,
        "{attempts:?}"
    );
    let mut calls = run.reader.0.lock().unwrap().clone();
    calls.sort();
    assert_eq!(calls, ["read.matches direct", "read.matches fallback"]);
    let receipt = run.receipt();
    let modes = receipt.modes.unwrap();
    let binding = &modes[&ToolName::from("read_matches")];
    assert_eq!(binding.qualified.as_str(), "read.matches");
    assert_eq!(binding.identity.tool, label());
    assert_eq!(binding.identity.mode.as_str(), "matches");
    assert_eq!(
        binding.identity.revision,
        frozen(TOOL).revision(&label().package).unwrap()
    );
    assert!(
        receipt
            .sent
            .unwrap()
            .iter()
            .any(|name| name == "read.matches")
    );
    let requests = run.provider.canonical_requests();
    assert_eq!(loaded(&requests[1]), ["read_matches"]);
    assert_eq!(run.agent.session().state().grants.active().count(), 0);
}

#[tokio::test]
async fn inline_modes_lower_under_safe_names_and_dispatch_to_the_declared_signature() {
    // No exposure setting means inline. Neither adapter should receive a
    // dotted definition, even when the host has no deferred catalog.
    let mut run = Run::with_declaration(&TOOL.replace(", exposure: deferred", ""));
    run.turn(direct("inline")).await;
    run.turn(direct("again")).await;
    let mut requests = run.provider.canonical_requests();
    let [first, next] = requests.as_mut_slice() else {
        panic!("expected the initial request and one follow-up")
    };
    assert_eq!(loaded(first), Vec::<&str>::new());
    assert_eq!(loaded(next), Vec::<&str>::new());
    let openai = verona_provider_openai::client::OpenAiClient::new().unwrap();
    let anthropic = verona_provider_anthropic::client::AnthropicClient::new().unwrap();
    let adapters: [(&str, &dyn ProviderAdapter); 2] =
        [("claude-opus-5-5", &anthropic), ("gpt-5.4", &openai)];
    for (model, adapter) in adapters {
        first.model = model.into();
        let body: Value = serde_json::from_slice(&adapter.lower(first).unwrap().body).unwrap();
        let names: Vec<_> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"read"));
        assert!(names.contains(&"read_matches"));
        assert!(names.contains(&"read_ranges"));
        assert!(names.iter().all(|name| !name.contains('.')));

        // The prior call stays in the provider history under its wire name.
        next.model = model.into();
        let body: Value = serde_json::from_slice(&adapter.lower(next).unwrap().body).unwrap();
        let previous = if let Some(items) = body["input"].as_array() {
            items
                .iter()
                .find(|item| item["type"] == "function_call" && item["call_id"] == "inline")
        } else {
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|message| message["content"].as_array().unwrap())
                .find(|block| block["type"] == "tool_use" && block["id"] == "inline")
        };
        assert_eq!(previous.unwrap()["name"], "read_matches");
    }
    let receipt = run.receipt();
    assert!(receipt.included.iter().any(|name| name == "read.matches"));
    let modes = receipt.modes.unwrap();
    let selected = &modes[&ToolName::from("read_matches")];
    assert_eq!(selected.qualified.as_str(), "read.matches");
    assert_eq!(selected.identity.mode.as_str(), "matches");
    assert_eq!(
        *run.reader.0.lock().unwrap(),
        ["read.matches inline", "read.matches again"]
    );
}

#[tokio::test]
async fn a_forced_tool_choice_uses_the_name_in_the_inline_definition() {
    let choice = ToolChoice::Tool {
        name: "read.matches".into(),
    };
    let declaration = TOOL.replace(", exposure: deferred", "");
    let mut run = Run::configured(&declaration, choice, std::convert::identity);
    run.turn(direct("forced")).await;
    let mut request = run.provider.canonical_requests().pop().unwrap();
    let openai = verona_provider_openai::client::OpenAiClient::new().unwrap();
    let anthropic = verona_provider_anthropic::client::AnthropicClient::new().unwrap();
    // Use a Messages model that supports forcing a particular tool.
    let adapters: [(&str, &dyn ProviderAdapter); 2] =
        [("claude-opus-4-8", &anthropic), ("gpt-5.4", &openai)];
    for (model, adapter) in adapters {
        request.model = model.into();
        let body: Value = serde_json::from_slice(&adapter.lower(&request).unwrap().body).unwrap();
        let selected = &body["tool_choice"]["name"];
        assert_eq!(selected, "read_matches");
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| &tool["name"] == selected)
        );
    }
    assert_eq!(*run.reader.0.lock().unwrap(), ["read.matches forced"]);
}

#[tokio::test]
async fn the_same_projected_input_reaches_native_search_and_portable_manuals() {
    let mut run = Run::start();
    run.turn(search("find", "read.matches")).await;
    run.turn(direct("first")).await;
    let mut request = run.provider.canonical_requests().pop().unwrap();
    let openai = verona_provider_openai::client::OpenAiClient::new().unwrap();
    let anthropic = verona_provider_anthropic::client::AnthropicClient::new().unwrap();
    let wire = |model: &str, adapter: &dyn ProviderAdapter, request: &mut CanonicalRequest| {
        request.model = model.into();
        let lowered = adapter.lower(request).unwrap();
        let body: Value = serde_json::from_slice(&lowered.body).unwrap();
        let sent = body.to_string();
        assert!(sent.contains("read_matches"), "{sent}");
        assert!(!sent.contains("@builtin//"));
        assert!(!sent.contains("output_schema"));
        assert!(!sent.contains("read_ranges"));
        body
    };
    let native = wire("gpt-5.4", &openai, &mut request);
    let result = native["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["type"] == "tool_search_output")
        .unwrap();
    assert_eq!(result["tools"][0]["name"], "read_matches");
    let projected = &result["tools"][0]["parameters"];
    assert_eq!(projected["properties"]["before"]["type"], "integer");
    let messages = wire("claude-opus-5-5", &anthropic, &mut request);
    let addition = messages["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .find(|part| part["type"] == "tool_addition")
        .unwrap();
    assert_eq!(addition["tool"]["definition"]["input_schema"], *projected);
    let fallbacks: [(&str, &dyn ProviderAdapter); 2] = [
        ("gpt-5.3-codex", &openai),
        ("claude-sonnet-4-6", &anthropic),
    ];
    for (model, provider) in fallbacks {
        let fallback = wire(model, provider, &mut request).to_string();
        assert!(fallback.contains("Loaded tool. Use call_tool"));
        assert!(!fallback.contains("tool_search_output"));
        assert!(fallback.contains("before"));
    }
}

#[tokio::test]
async fn a_fold_keeps_inherited_modes_and_a_sibling_must_load_its_own() {
    let mut run = Run::start();
    let open = |id| Turn::new().tool_call(id, "scope_enter", json!({"goal":"Check a section."}));
    let enter = run.turn(search("inherit", "read.ranges")).await;
    assert_ne!(enter[0]["is_error"], true);
    run.turn(open("first")).await;
    run.turn(search("local", "read.matches")).await;
    run.turn(direct("inside")).await;
    let closed = run
        .turn(Turn::new().tool_call("close", "scope_finish", json!({"narrative":"Done."})))
        .await;
    assert_ne!(closed[0]["is_error"], true, "{closed:?}");
    run.turn(open("sibling")).await;
    let after = run
        .turn(direct("outside").tool_call("inherited", "read_ranges", json!({"path":"still"})))
        .await;
    assert_eq!(after[0]["is_error"], true);
    assert_ne!(after[1]["is_error"], true);
    let requests = run.provider.canonical_requests();
    assert_eq!(loaded(&requests[3]), ["read_ranges", "read_matches"]);
    assert_eq!(loaded(&requests[5]), ["read_ranges"]);
    assert_eq!(loaded(&requests[6]), ["read_ranges"]);
    run.turn(search("reload", "read.matches")).await;
    run.turn(direct("again")).await;
    assert_eq!(
        *run.reader.0.lock().unwrap(),
        [
            "read.matches inside",
            "read.ranges still",
            "read.matches again"
        ]
    );
}

#[tokio::test]
async fn a_rewind_or_retained_call_pair_never_supplies_a_mode_definition() {
    for tool in ["scope_rewind", "scope_fold"] {
        let mut run = Run::start();
        run.turn(search("find", "read.matches")).await;
        run.turn(direct("work")).await;
        let offers = run
            .turn(Turn::new().tool_call("offers", tool, json!({})))
            .await;
        let cut = &offers[0]["structured"]["scope_cut_offers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["label"] == "Start of the current user request")
            .unwrap()["handle"];
        let args = if tool == "scope_fold" {
            json!({"cut":cut, "goal":"Save the work.", "rung":"trace","trace_calls":["work"],"narrative":"Verified."})
        } else {
            json!({"cut":cut,"lessons":"Continue with another file."})
        };
        let changed = run.turn(Turn::new().tool_call("choose", tool, args)).await;
        assert_ne!(changed[0]["is_error"], true, "{changed:?}");
        let refused = run.turn(direct("try_again")).await;
        assert_eq!(refused[0]["is_error"], true);
        assert_eq!(*run.reader.0.lock().unwrap(), ["read.matches work"]);
        let request = run.provider.canonical_requests().pop().unwrap();
        assert_eq!(loaded(&request), Vec::<&str>::new());
        assert!(
            !run.receipt()
                .modes
                .unwrap()
                .contains_key(&ToolName::from("read_matches"))
        );
        let calls = request
            .items
            .iter()
            .flat_map(|i| i.item.tool_calls())
            .filter(|c| c.id.as_str() == "work")
            .count();
        let results = request
            .items
            .iter()
            .flat_map(|i| i.item.tool_results())
            .filter(|r| r.call_id.as_str() == "work")
            .count();
        assert_eq!(
            (calls, results),
            if tool == "scope_fold" { (1, 1) } else { (0, 0) }
        );
    }
}

#[test]
fn the_full_inventory_rejects_collisions_and_does_not_reserve_names_in_a_child() {
    let capture = frozen(TOOL);
    let registry = registered(&capture, &Arc::new(Reader::default()));
    let session = new_session();
    let mut collision = RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &registry);
    collision.pin_packages(session.store(), &capture).unwrap();
    let mode = registry.get("read.matches").unwrap().native_mode().unwrap();
    collision
        .base
        .tools
        .push(verona_provider::request::ToolDefinition::function(
            "host-tool",
            "read_matches",
            "Other operation.",
            json!({"type":"object"}),
        ));
    assert!(matches!(
        collision.with_native_mode(mode, &SchemaSubset::full("test")),
        Err(NativeInputError::Collision)
    ));
    let mut child = bind(&capture, &registry, &session);
    verona_context::tool_search::declare(&mut child.base, &registry);
    child.retain_tools(|name| name != "read.matches");
    let (projected, _) = child.for_model(&"scripted".into(), None);
    assert!(
        !projected
            .system
            .iter()
            .any(|block| block.text.contains("Search for read.matches:"))
    );
    assert!(child.deferred_tools().get("read.matches").is_none());
    assert!(child.native_projection("read.matches").is_none());
    assert!(
        !child
            .modes()
            .any(|(_, mode)| mode.identity().mode.as_str() == "matches")
    );
}

#[tokio::test]
async fn literal_help_never_activates_the_mode_or_grants_its_call() {
    use verona_model::{
        capability::Manual,
        entry::{CapabilityAction, Retention},
    };
    let mut run = Run::start();
    let s = run.agent.session_mut();
    let reference = crate::capabilities::store_manual(
        s.store(),
        &Manual {
            name: "read_matches".into(),
            description: "About matching".into(),
            body: "Search for read.matches before calling it.".into(),
        },
    )
    .unwrap();
    s.change_capability(
        reference,
        CapabilityAction::Add,
        Retention::Region,
        ActorRef::User,
    )
    .unwrap();
    let attempted = run.turn(direct("help-only")).await;
    assert_eq!(attempted[0]["is_error"], true);
    assert_eq!(run.reader.0.lock().unwrap().len(), 0);
    assert_eq!(run.agent.session().state().grants.active().count(), 0);
    assert_eq!(run.receipt().modes.unwrap().len(), 1);
    run.turn(search("find", "read.matches")).await;
    run.agent.scheduler.rules.push(
        Layer::Session,
        Rule::deny(ToolSelector::name("read.matches")),
    );
    let denied = run
        .turn(Turn::new().tool_call(
            "denied",
            "call_tool",
            json!({
                "name":"read_matches","arguments":{"path":"refused"}
            }),
        ))
        .await;
    assert_eq!(denied[0]["decision"]["effect"], "deny");
    assert_eq!(run.reader.0.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn reopening_with_a_new_build_keeps_old_receipts_and_refuses_replacement_code() {
    let mut run = Run::start();
    run.turn(search("find", "read.matches")).await;
    run.turn(direct("first")).await;
    let receipt = run.receipt();
    let s = run.agent.session();
    let original = s
        .state()
        .invocations
        .records()
        .max_by_key(|r| r.input.observed_through_seq)
        .unwrap()
        .clone();
    let frozen = |session: &Session| {
        session
            .store()
            .get(original.input.request_ref.as_digest())
            .unwrap()
            .bytes
    };
    let bytes = frozen(s);
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    let newer = prepare(TOOL)
        .freeze([(label(), implementation(b"replacement"))])
        .unwrap();
    let reader = Arc::new(Reader::default());
    let registry = registered(&newer, &reader);
    let expected = receipt.modes.as_ref().unwrap()[&ToolName::from("read_matches")]
        .identity
        .revision;
    assert_ne!(Some(expected), newer.revision(&label().package));
    let setup = LoopSetup {
        adapter: Arc::<ScriptedProvider>::clone(&run.provider),
        credentials: Credentials::None,
        preamble: bind(&newer, &registry, &reopened),
        tools: Arc::new(registry),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted"))
            .with_max_iterations(NonZeroUsize::MIN),
    }
    .with_scope_tools()
    .unwrap();
    run.agent = AgentLoop::start(reopened, setup).unwrap();
    let rejected = run.turn(direct("replacement")).await;
    assert_eq!(rejected[0]["is_error"], true, "{rejected:?}");
    assert_eq!(reader.0.lock().unwrap().len(), 0);
    assert_eq!(*run.reader.0.lock().unwrap(), ["read.matches first"]);
    let reopened = run.agent.session();
    assert_eq!(frozen(reopened), bytes);
    assert_eq!(
        ToolReceipt::read(reopened.store(), &original).unwrap(),
        receipt
    );
}

#[tokio::test]
async fn a_mapped_but_omitted_definition_provides_no_delivery_receipt() {
    use verona_provider::adapter::{Change, Transformation};
    let mut run = Run::start();
    run.turn(search("find", "read.matches")).await;
    run.turn(direct("first")).await;
    let request = run.provider.canonical_requests().pop().unwrap();
    let source = request
        .items
        .iter()
        .find(|i| i.tool_load.is_some())
        .unwrap()
        .source
        .clone();
    let s = run.agent.session();
    let mut record = s
        .state()
        .invocations
        .records()
        .max_by_key(|r| r.input.observed_through_seq)
        .unwrap()
        .clone();
    let changed = Transformation {
        source,
        block: None,
        change: Change::Omitted {
            reason: "adapter limit".into(),
        },
    };
    record.input.reported_transformations_ref = Some(s.put_json(&[changed]).unwrap());
    let receipt = ToolReceipt::read(s.store(), &record).unwrap();
    assert_eq!(receipt.modes.unwrap().len(), 1);
    assert!(!receipt.sent.unwrap().iter().any(|n| n == "read.matches"));
    record.input.source_map_ref = None;
    assert_eq!(ToolReceipt::read(s.store(), &record).unwrap().modes, None);
}

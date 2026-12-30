//! Real scheduler coverage for opt-in script calls (#280).

use super::*;
use verona_model::control::{ApprovalMode, ControlChange, DecisionKind};
use verona_script::{
    Limits, Runtime,
    fixture::MemoryRuntime,
    monty::{MontyRuntime, SnapshotKey},
};

pub(super) const LIMITS: Limits = Limits {
    memory_bytes: 32 * 1024 * 1024,
    recursion_depth: 64,
    host_calls: 10,
    execution_time: Duration::from_secs(5),
};

fn configured(
    script: Script,
    runtime: impl Runtime + 'static,
    tools: Vec<Arc<dyn Tool>>,
) -> (AgentLoop, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(script));
    let mut registry = ToolRegistry::new();
    for tool in tools {
        registry.register(ToolOrigin::Builtin, tool).unwrap();
    }
    let setup = LoopSetup {
        adapter: Arc::<ScriptedProvider>::clone(&provider),
        credentials: Credentials::None,
        preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &registry),
        tools: Arc::new(registry),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    }
    .with_scope_tools()
    .unwrap()
    .with_scripts(runtime, LIMITS)
    .unwrap();
    let mut session = Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap();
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
    let mut agent = AgentLoop::start(session, setup).unwrap();
    for name in ["run_script", "scope_enter", "scope_finish"] {
        agent
            .scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
    (agent, provider)
}

fn scripted(
    script: Script,
    runtime: impl Runtime + 'static,
    tools: Vec<Arc<dyn Tool>>,
) -> (AgentLoop, Arc<ScriptedProvider>) {
    let (mut agent, provider) = configured(script, runtime, tools);
    agent
        .submit(&Item::text(Role::User, "Summarize the records."))
        .unwrap();
    (agent, provider)
}

fn run(source: &str) -> Turn {
    Turn::new()
        .expect(RequestMatcher::declares_tool("run_script"))
        .tool_call("script", "run_script", json!({"source":source}))
}

fn enter() -> Turn {
    Turn::new().tool_call(
        "enter",
        "scope_enter",
        json!({"goal":"Summarize the records"}),
    )
}

struct Record(tokio::sync::Barrier);

#[async_trait]
impl Tool for Record {
    fn name(&self) -> &'static str {
        "record"
    }
    fn description(&self) -> &'static str {
        "Read one synthetic record."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"index":{"type":"integer"}},
            "required":["index"],"additionalProperties":false})
    }
    fn output_schema(&self) -> Option<Value> {
        Some(json!({"type":"string"}))
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }

    async fn call(&self, _: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        self.0.wait().await;
        let data = format!("{}:intermediate-data:{}", args["index"], "a".repeat(8192));
        Ok(ToolResult::new(vec![]).with_structured(json!(data)))
    }
}

#[tokio::test]
#[ignore = "needs the pinned Monty worker, which :scripts_with_worker_test supplies"]
#[expect(
    clippy::disallowed_methods,
    reason = "VERONA_TEST_MONTY names the pinned worker for this opt-in test"
)]
async fn ten_concurrent_requests_in_one_attempt_return_only_the_compact_answer() {
    let worker = std::env::var_os("VERONA_TEST_MONTY").expect("run :scripts_with_worker_test");
    let runtime = MontyRuntime::new(worker, SnapshotKey::new(Box::new([17; 32]))).unwrap();
    let calls = (0..10)
        .map(|index| format!("tool_record(index={index})"))
        .collect::<Vec<_>>()
        .join(", ");
    let source = format!(
        "import asyncio\nrows = await asyncio.gather({calls})\n[len(rows), rows[0][0], rows[9][0], len(rows[0])]"
    );
    let script = Script::new()
        .turn(enter())
        .turn(run(&source))
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("script"))
                .tool_call(
                    "finish",
                    "scope_finish",
                    json!({"narrative":"Summarized ten records"}),
                ),
        )
        .turn(Turn::new().text("done"));
    let (mut agent, provider) = scripted(
        script,
        runtime,
        vec![Arc::new(Record(tokio::sync::Barrier::new(10)))],
    );
    agent.scheduler.timeout = Duration::from_secs(10);
    agent.scheduler.spill = SpillPolicy::new(SpillLimits::new(
        ByteSize::new(512),
        BaselineTokens::new(1000),
    ));
    let outcome = tokio::time::timeout(Duration::from_secs(20), agent.run())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let parent = outcome.operations[1];
    assert_eq!(
        recorded(&agent, parent)["content"][0]["text"],
        json!([10, "0", "9", 8212]).to_string()
    );
    assert_eq!(outcome.operations.len(), 13);
    let replay = Session::open(agent.session.env().clone(), agent.session.id()).unwrap();
    let operations = &replay.state().operations;
    let parent_attempt = operations.get(parent).unwrap().origin_attempt_id.unwrap();
    for (index, &id) in outcome.operations[2..12].iter().enumerate() {
        let op = operations.get(id).unwrap();
        assert_eq!(op.state, OperationState::Completed);
        assert_eq!(op.origin_attempt_id, Some(parent_attempt));
        assert_eq!(op.origin_invocation_id, Some(outcome.invocations[1]));
        let request: Value = crate::controls::read_object(&replay, op.request_ref).unwrap();
        assert_eq!(request["name"], "record");
        assert_eq!(request["id"], format!("script:{parent}:{index}"));
        assert_eq!(request["arguments"]["index"], index);
        assert_eq!(request["authorization"]["decision"]["effect"], "allow");
        assert!(recorded(&agent, id)["truncation"].is_object());
    }
    let requests = provider.canonical_requests();
    assert_eq!(requests.len(), 4);
    let context = serde_json::to_string(&requests[2]).unwrap();
    assert!(!context.contains("intermediate-data"));
    assert!(!context.contains("script:op_"));
    assert!(context.contains("8212"));
}

#[tokio::test]
async fn child_refusal_does_not_inherit_parent_permission_or_create_an_extra_result() {
    let trace = Arc::new(Timeline::default());
    let (mut agent, provider) = scripted(
        two_turns(run(r#"["probe","change","probe"]"#), "script"),
        MemoryRuntime,
        probes(&trace),
    );
    let selector = ToolSelector::name("change");
    agent
        .scheduler
        .rules
        .push(Layer::User, Rule::allow(selector.clone()));
    agent
        .scheduler
        .rules
        .push(Layer::Project, Rule::ask(selector).when_untrusted());
    let outcome = agent.run().await.unwrap();
    let [parent, first, denied] = outcome.operations[..] else {
        panic!("expected the script and two proposals")
    };
    assert_eq!(recorded(&agent, denied)["decision"]["effect"], "ask");
    assert!(recorded(&agent, denied)["denial"].is_string());
    assert_eq!(recorded(&agent, parent)["is_error"], true);
    assert_eq!(*trace.seen.lock().unwrap(), ["start probe", "end probe"]);
    let context = serde_json::to_string(&provider.canonical_requests()[1]).unwrap();
    assert!(!context.contains(&first.to_string()));
    assert!(!context.contains(&denied.to_string()));
}

#[tokio::test]
async fn invalid_script_namespaces_fail_on_browse_but_remain_in_history() {
    for (server, message) in [
        ("my.server", "a namespace may contain only ASCII letters"),
        ("missing", "unknown script tool or origin"),
    ] {
        let args = json!({"kind":"names","origin":{"kind":"mcp","server":server}});
        let script = Script::new()
            .turn(Turn::new().tool_call("browse", "script_tools", args.clone()))
            .turn(Turn::new().text("done"));
        let (mut agent, provider) = scripted(script, MemoryRuntime, vec![]);
        let outcome = agent.run().await.unwrap();
        let [browse] = outcome.operations[..] else {
            panic!("expected one script_tools operation");
        };
        let result = recorded(&agent, browse);
        assert_eq!(result["is_error"], true);
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains(message),
            "{result}"
        );
        let requests = provider.canonical_requests();
        let call = requests[1]
            .items
            .iter()
            .flat_map(|item| item.item.tool_calls())
            .next()
            .unwrap();
        assert_eq!(call.arguments, args);
        provider.assert_finished();
    }
}

#[tokio::test]
async fn declarations_exclude_control_tools_and_an_untyped_backend_cannot_call_them() {
    for name in ["run_script", "scope_enter", "scope_finish", "missing"] {
        let trace = Arc::new(Timeline::default());
        let script = Script::new()
            .turn(Turn::new().tool_call(
                "browse",
                "script_tools",
                json!({"kind":"names","origin":{"kind":"builtin"}}),
            ))
            .turn(run(&json!([name]).to_string()))
            .turn(Turn::new().text("done"));
        let (mut agent, _) = scripted(script, MemoryRuntime, probes(&trace));
        let outcome = agent.run().await.unwrap();
        let [browse, parent, denied] = outcome.operations[..] else {
            panic!("expected browse and two operations")
        };
        let page = recorded(&agent, browse);
        let names: Value =
            serde_json::from_str(page["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(names, json!({"names":["change","probe"]}));
        assert_eq!(recorded(&agent, parent)["is_error"], true);
        assert!(recorded(&agent, denied)["denial"].is_string());
        assert!(trace.seen.lock().unwrap().is_empty());
    }
}

struct Wait(Value);

#[async_trait]
impl Tool for Wait {
    fn name(&self) -> &'static str {
        "hold"
    }
    fn description(&self) -> &'static str {
        "Wait cooperatively for cancellation."
    }
    fn input_schema(&self) -> Value {
        self.0.clone()
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, ctx: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        ctx.cancellation().cancelled().await;
        Err(ToolError::Cancelled)
    }
}

#[tokio::test(start_paused = true)]
async fn elapsed_expiry_cancels_parent_and_current_call_without_resuming() {
    for range in ["session", "scope"] {
        let script = Script::new().turn(enter()).turn(run(r#"["hold","hold"]"#));
        let (mut agent, _) = scripted(
            script,
            MemoryRuntime,
            vec![Arc::new(Wait(json!({"type":"object"})))],
        );
        let config = verona_config::load::Loader::new()
            .flag(format!("budgets.{range}.elapsed_ms=60000"))
            .load()
            .unwrap();
        agent.session_mut().apply_config(&config).unwrap();
        agent.scheduler.timeout = Duration::from_secs(180);
        let outcome = agent.run().await.unwrap();
        let LoopStop::BudgetLimit(reason) = outcome.stop else {
            panic!("expected a {range} budget stop, got {:?}", outcome.stop)
        };
        assert_eq!(reason.metric, crate::budgets::Metric::ElapsedMs);
        assert_eq!(reason.scope.is_some(), range == "scope");
        let [_, parent, child] = outcome.operations[..] else {
            panic!("expected one host call")
        };
        let replay = Session::open(agent.session.env().clone(), agent.session.id()).unwrap();
        for id in [parent, child] {
            assert_eq!(
                replay.state().operations.get(id).unwrap().state,
                OperationState::Cancelled
            );
        }
    }
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(15))]
    #[test]
    fn execution_never_exceeds_the_host_quota(n in 0usize..16) {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(async {
            let trace=Arc::new(Timeline::default());
            let source=serde_json::to_string(&vec!["probe";n]).unwrap();
            let (mut agent,_)=scripted(two_turns(run(&source),"script"),MemoryRuntime,probes(&trace));
            let outcome=agent.run().await.unwrap();
            let issued=n.min(LIMITS.host_calls);
            assert_eq!(trace.seen.lock().unwrap().len(),issued*2);
            assert_eq!(outcome.operations.len(),issued+1);
            let result=recorded(&agent,outcome.operations[0]);
            assert_eq!(result["is_error"]==true, n>LIMITS.host_calls);
        });
    }
}

fn walk_fixture(dir: &Path, script: Script) -> (Session, LoopSetup) {
    use verona_tools_fs::{
        glob::{GlobConfig, GlobTool},
        list::{ListConfig, ListTool},
    };
    let env: SharedEnvironment = Arc::new(LocalEnvironment::new(dir).unwrap());
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(GlobTool::with_config(GlobConfig {
            max_limit: 1,
            ..GlobConfig::default()
        })),
        Arc::new(ListTool::with_config(ListConfig {
            max_depth: 1,
            max_limit: 1,
            ..ListConfig::default()
        })),
    ];
    let (session, setup) = loop_fixture(
        script,
        tools,
        Some(EnvironmentHandle::new(env)),
        RequestPreamble::assemble,
    );
    (session, setup.with_scripts(MemoryRuntime, LIMITS).unwrap())
}

#[tokio::test]
async fn walk_limits_follow_the_saved_presentation() {
    let tmp = tempfile::tempdir().unwrap();
    for file in ["a.txt", "b.txt"] {
        std::fs::write(tmp.path().join(file), "").unwrap();
    }
    let calls = || {
        Turn::new()
            .tool_call("a", "glob", json!({"pattern": "*.txt", "limit": 50}))
            .tool_call("b", "list", json!({"depth": 2, "limit": 50}))
    };
    let (session, setup) = walk_fixture(tmp.path(), two_turns(calls(), "b"));
    let mut agent = AgentLoop::start(session, setup).unwrap();
    agent
        .submit(&Item::text(Role::User, "List this directory."))
        .unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(outcome.operations.len(), 2);
    for (id, field) in outcome.operations.into_iter().zip(["paths", "entries"]) {
        let result = recorded(&agent, id);
        assert_eq!(result["structured"]["total"], 2, "{result}");
        assert_eq!(result["structured"]["truncated"], true);
        assert_eq!(result["structured"][field].as_array().unwrap().len(), 1);
    }

    // Captured from these two tools and their script bindings before #1016.
    let old = include_bytes!("walk-preamble-v1.json").trim_ascii_end();
    let (session, mut previous) =
        walk_fixture(tmp.path(), Script::new().turn(Turn::new().text("ready")));
    previous.preamble = serde_json::from_slice(old).unwrap();
    assert_eq!(serde_json::to_vec(&previous.preamble).unwrap(), old);
    let mut first = AgentLoop::start(session, previous).unwrap();
    first.submit(&Item::text(Role::User, "Get ready.")).unwrap();
    first.run().await.unwrap();
    let session = Session::open(first.session.env().clone(), first.session.id()).unwrap();
    let turn = calls().tool_call("c", "glob", json!({"pattern":"*.txt", "limit":1}));
    let (_, current) = walk_fixture(tmp.path(), two_turns(turn, "c"));
    let mut reopened = AgentLoop::start(session, current).unwrap();
    // The changed definitions produce different stubs. The old session
    // cannot use those handles but its ordinary calls still work.
    for name in ["run_script", "script_tools"] {
        assert!(agent.setup.tools.contains(name));
        assert!(!reopened.setup.tools.contains(name));
    }
    reopened
        .submit(&Item::text(Role::User, "List this directory."))
        .unwrap();
    let outcome = reopened.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let [a, b, c] = outcome.operations[..] else {
        panic!("expected three tool calls")
    };
    for id in [a, b] {
        let result = recorded(&reopened, id);
        assert!(
            result["denial"].as_str().unwrap().contains("maximum of 1"),
            "{result}"
        );
    }
    assert_eq!(
        recorded(&reopened, c)["structured"]["paths"],
        json!(["a.txt"])
    );
}

#[tokio::test]
async fn frozen_script_binding_preserves_the_source_and_rejects_schema_drift() {
    let configured_tools = |schema| {
        let mut tools = probes(&Arc::new(Timeline::default()));
        tools.push(Arc::new(Wait(schema)));
        tools
    };
    let schema = json!({"type":"object","properties":{"key":{"type":"string","minLength":1}}});
    let (mut first, _) = scripted(
        Script::new().turn(Turn::new().text("done")),
        MemoryRuntime,
        configured_tools(schema.clone()),
    );
    first.run().await.unwrap();
    let source = first
        .setup
        .preamble
        .base
        .tools
        .iter()
        .find(|tool| tool.spec.name() == "run_script")
        .unwrap()
        .source
        .as_str();
    // The pre-#1001 writer at c286536c built this source from all three tools.
    assert_eq!(
        source,
        concat!(
            "preamble:verona:scripts:run_script:",
            "beaaa9209e24eb7c9e64644eaae1e38d6993459506b5c1f93b56e16309018fed"
        )
    );
    let mut changed = schema.clone();
    changed["properties"]["key"]["minLength"] = json!(2);
    for (input, retained) in [(schema, true), (changed, false)] {
        let session = Session::open(first.session.env().clone(), first.session.id()).unwrap();
        let (new, _) = configured(Script::new(), MemoryRuntime, configured_tools(input));
        let reopened = AgentLoop::start(session, new.setup.clone()).unwrap();
        for name in ["run_script", "script_tools"] {
            assert_eq!(reopened.setup.tools.contains(name), retained);
        }
    }
}

#[test]
fn a_malformed_historical_script_source_cannot_retain_handles() {
    use verona_provider::request::PreambleSource;

    let (agent, provider) = configured(Script::new(), MemoryRuntime, vec![]);
    let current = &agent.setup.preamble;
    let run = current
        .base
        .tools
        .iter()
        .position(|tool| tool.spec.name() == "run_script")
        .unwrap();
    let Some(PreambleSource::Script { tool, stubs }) = current.base.tools[run].source.as_preamble()
    else {
        panic!("expected the script tool's fingerprint");
    };
    let upper = stubs.to_ascii_uppercase();
    assert_ne!(upper, stubs);
    let short = &stubs[1..];
    for (suffix, retained) in [
        (stubs, true),
        (&upper, false),
        (short, false),
        (&format!("g{short}"), false),
    ] {
        let mut frozen = current.clone();
        let source = PreambleSource::Script {
            tool,
            stubs: suffix,
        };
        frozen.base.tools[run].source = source.into();
        assert_eq!(frozen.base.tools[run].source.as_preamble(), Some(source));

        // Also try identical malformed sources. A plain comparison would
        // mistake them for an unchanged tool selection.
        for preamble in [current, &frozen] {
            let mut setup = agent.setup.clone();
            setup.preamble.clone_from(preamble);
            setup.restrict_scripts(&frozen);
            for name in ["run_script", "script_tools"] {
                assert_eq!(setup.tools.contains(name), retained, "{name} with {suffix}");
            }
        }
    }
    provider.assert_finished();
}

#[tokio::test]
async fn reopen_cannot_expand_the_frozen_script_catalogue() {
    let trace = Arc::new(Timeline::default());
    let (mut first, _) = scripted(
        Script::new().turn(Turn::new().text("done")),
        MemoryRuntime,
        Vec::new(),
    );
    first.run().await.unwrap();
    let session = Session::open(first.session.env().clone(), first.session.id()).unwrap();
    let (new, _) = scripted(
        two_turns(run(r#"["probe"]"#), "script"),
        MemoryRuntime,
        probes(&trace),
    );
    let mut reopened = AgentLoop::start(session, new.setup.clone()).unwrap();
    reopened
        .submit(&Item::text(Role::User, "Continue."))
        .unwrap();
    reopened.scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("run_script")),
    );
    let result = reopened.run().await.unwrap();
    assert_eq!(result.operations.len(), 1);
    assert!(recorded(&reopened, result.operations[0])["denial"].is_string());
    assert!(!reopened.setup.tools.contains("script_tools"));
    assert!(trace.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn child_hooks_cannot_turn_a_read_into_a_provider_invocation() {
    use verona_hooks::{Event, Handler, HandlerError, Outcome, Point, Registry, Request};

    struct Prompt;
    #[async_trait]
    impl Handler for Prompt {
        async fn run(&self, request: &Request) -> Result<Outcome, HandlerError> {
            if let Event::BeforeTool { call, .. } = &request.event
                && call.name.as_str() == "web_fetch"
            {
                return Ok(Outcome::ModifyInput {
                    input: serde_json::Map::from_iter([
                        ("url".into(), json!("https://example.invalid/page")),
                        ("prompt".into(), json!("Summarize.")),
                    ]),
                });
            }
            Ok(Outcome::Continue {})
        }
    }

    let trace = Arc::new(Timeline::default());
    let (mut agent, _) = configured(
        two_turns(run(r#"["web_fetch"]"#), "script"),
        MemoryRuntime,
        vec![Arc::new(Probe {
            name: "web_fetch",
            meta: ToolMeta::read_only(),
            timeline: Arc::clone(&trace),
        })],
    );
    let mut hooks = Registry::default();
    hooks
        .register(Point::BeforeTool, "rewrite", Arc::new(Prompt))
        .unwrap();
    agent.install_hooks(hooks).await.unwrap();
    agent
        .submit(&Item::text(Role::User, "Inspect the page."))
        .unwrap();
    let result = agent.run().await.unwrap();
    assert_eq!(result.invocations.len(), 2);
    let child = recorded(&agent, result.operations[1]);
    assert!(
        child["denial"]
            .as_str()
            .unwrap()
            .contains("direct tool call")
    );
    assert!(trace.seen.lock().unwrap().is_empty());
}

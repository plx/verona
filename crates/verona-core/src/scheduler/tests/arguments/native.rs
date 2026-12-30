//! Direct and deferred native calls keep the generating contract (#1582).

use std::borrow::Cow;

use super::*;
use verona_tools::schema::SchemaSubset;
use verona_tools::validate::{SchemaBoundary, SchemaCache};

fn configured(script: Script, deferred: bool) -> (AgentLoop, Arc<Configure>) {
    let document = json!({
        "type":"object", "additionalProperties":false,
        "properties":{"before":{"$ref":"#/$defs/count"}},
        "required":["before"],
        "$defs":{
            "count":{"type":"integer","minimum":0},
            "unused":{"type":"string","description":"hidden declaration"}
        }
    });
    let schema = SchemaCache::new()
        .native(
            &"@user//config:matches".parse().unwrap(),
            Blake3Digest::of(b"first"),
            SchemaBoundary::Arguments,
            document.to_string().as_bytes(),
        )
        .unwrap();
    let tool = Arc::new(Configure::with_schema(document));
    let agent = agent_with_preamble(
        script,
        vec![Arc::<Configure>::clone(&tool)],
        None,
        |prompt, tools| {
            let preamble = if deferred {
                RequestPreamble::assemble_with_deferred(prompt, tools, |_| true)
            } else {
                RequestPreamble::assemble(prompt, tools)
            };
            preamble
                .with_native_input(
                    "configure",
                    &schema,
                    &SchemaSubset::new("limited", ["minimum"]),
                )
                .unwrap()
        },
    );
    (agent, tool)
}

#[derive(Default)]
struct ChangeCount {
    observed: Mutex<Vec<String>>,
}

#[async_trait]
impl Handler for ChangeCount {
    async fn run(&self, request: &Request) -> Result<Outcome, HandlerError> {
        let verona_hooks::Event::BeforeTool { call, .. } = &request.event else {
            return Ok(Outcome::Continue {});
        };
        if call.name.as_str() == BuiltinTool::ToolSearch.name() {
            return Ok(Outcome::Continue {});
        }
        self.observed
            .lock()
            .unwrap()
            .push(call.id.as_str().to_owned());
        let count = if call.id.as_str() == "rewritten" {
            -1
        } else {
            3
        };
        Ok(Outcome::ModifyInput {
            input: serde_json::Map::from_iter([("before".to_owned(), json!(count))]),
        })
    }
}

fn projected(request: &CanonicalRequest) -> bool {
    let direct = request
        .preamble
        .tools
        .iter()
        .find_map(|tool| match &tool.spec {
            ToolSpec::Function {
                name, input_schema, ..
            } if name == "configure" => Some(input_schema),
            _ => None,
        });
    let loaded = request
        .items
        .iter()
        .filter_map(|item| item.tool_load.as_ref())
        .find(|load| load.name == "configure")
        .map(|load| &load.input_schema);
    direct.or(loaded).is_some_and(|schema| {
        schema["properties"]["before"] == json!({"type":"integer"}) && schema.get("$defs").is_none()
    })
}

#[tokio::test]
async fn direct_and_fallback_validate_before_hooks_and_authorize_only_final_values() {
    for deferred in [false, true] {
        let mut script = Script::new();
        let mut turn = Turn::new().expect(RequestMatcher::new("reachable projection", projected));
        if deferred {
            script = script.turn(
                Turn::new()
                    .expect(RequestMatcher::new("deferred input starts hidden", |r| {
                        !projected(r)
                    }))
                    .tool_call("search", "tool_search", json!({"query":"configure"})),
            );
            turn = turn
                .tool_call(
                    "envelope",
                    "call_tool",
                    json!({"name":"configure","arguments":"{\"before\":1}"}),
                )
                .tool_call(
                    "stringified",
                    "call_tool",
                    json!(r#"{"name":"configure","arguments":{"before":1}}"#),
                )
                .tool_call(
                    "malformed",
                    "call_tool",
                    json!(r#"{"name":"configure","arguments":"private malformed input"}"#),
                );
        }
        for (id, count) in [
            ("negative", json!(-1)),
            ("quoted", json!("1")),
            ("rewritten", json!(1)),
            ("accepted", json!(2)),
        ] {
            let arguments = json!({"before":count});
            turn = if deferred {
                turn.tool_call(
                    id,
                    "call_tool",
                    json!({"name":"configure","arguments":arguments}),
                )
            } else {
                turn.tool_call(id, "configure", arguments)
            };
        }
        let script = script.turn(turn).turn(
            Turn::new()
                .expect(RequestMatcher::contains_text(
                    "Hook rewrite changed the tool arguments",
                ))
                .expect(RequestMatcher::contains_text("configured"))
                .text("done"),
        );
        let (mut agent, tool) = configured(script, deferred);
        let changes = Arc::new(ChangeCount::default());
        let mut hooks = Registry::default();
        hooks
            .register(
                Point::BeforeTool,
                "rewrite",
                Arc::<ChangeCount>::clone(&changes),
            )
            .unwrap();
        agent.install_hooks(hooks).await.unwrap();
        let outcome = agent.run().await.unwrap();
        assert_eq!(outcome.stop, LoopStop::EndTurn);
        assert_eq!(*changes.observed.lock().unwrap(), ["rewritten", "accepted"]);
        assert_eq!(tool.calls(), [json!({"before":3})]);
        let requests: Vec<_> = outcome
            .operations
            .iter()
            .map(|&id| request(&agent, id))
            .filter(|request| {
                request.get("authorization").is_some() && request["name"] != "tool_search"
            })
            .collect();
        assert_eq!(requests.len(), if deferred { 7 } else { 4 });
        let (last, refused) = requests.split_last().unwrap();
        assert_eq!(last["name"], "configure");
        assert_eq!(last["arguments"], json!({"before":3}));
        for request in refused {
            assert!(request["authorization"]["denial"].is_string());
            assert!(
                !request["authorization"]["denial"]
                    .as_str()
                    .unwrap()
                    .contains("private malformed input")
            );
            assert!(request["authorization"].get("argument_repairs").is_none());
        }
    }
}

#[tokio::test]
async fn a_script_uses_the_frozen_native_input_across_suspensions() {
    // MemoryRuntime sends an empty input first, then the previous reply.
    // Only the first value is valid under the canonical contract.
    let document = json!({
        "type":"object", "additionalProperties":false, "required":["input"],
        "properties":{"input":{"type":"string","maxLength":0}}
    });
    let schema = SchemaCache::new()
        .native(
            &"@user//config:input".parse().unwrap(),
            Blake3Digest::of(b"script"),
            SchemaBoundary::Arguments,
            document.to_string().as_bytes(),
        )
        .unwrap();
    for count in 1..=2 {
        let tool = Arc::new(Configure::with_schema(document.clone()));
        let source = json!(vec!["configure"; count]).to_string();
        let turn = Turn::new().tool_call("script", "run_script", json!({"source": source}));
        let (session, setup) = loop_fixture(
            two_turns(turn, "script"),
            vec![Arc::<Configure>::clone(&tool)],
            None,
            |prompt, tools| {
                RequestPreamble::assemble(prompt, tools)
                    .with_native_input(
                        "configure",
                        &schema,
                        &SchemaSubset::new("limited", ["maxLength"]),
                    )
                    .unwrap()
            },
        );
        let setup = setup
            .with_scripts(verona_script::fixture::MemoryRuntime, scripts::LIMITS)
            .unwrap();
        let mut agent = AgentLoop::start(session, setup).unwrap();
        agent.scheduler.rules.push(
            Layer::Session,
            Rule::allow(ToolSelector::name(BuiltinTool::RunScript.name())),
        );
        agent
            .submit(&Item::text(Role::User, "Run the script."))
            .unwrap();
        let outcome = agent.run().await.unwrap();
        assert_eq!(outcome.operations.len(), count + 1);
        assert_eq!(tool.calls(), [json!({"input":""})]);
        let parent = recorded(&agent, outcome.operations[0]);
        assert_eq!(parent["is_error"] == true, count == 2);
        if count == 2 {
            let denied = request(&agent, outcome.operations[2]);
            assert_eq!(denied["arguments"], json!({"input":"configured"}));
            let authorization = &denied["authorization"];
            assert!(
                authorization["denial"]
                    .as_str()
                    .unwrap()
                    .contains("tool arguments schema")
            );
            assert!(authorization.get("argument_repairs").is_none());
        }
    }
}

#[tokio::test]
async fn resolving_a_skill_uri_cannot_authorize_an_out_of_contract_path() {
    use verona_skills::discover::{Root, discover};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let package = root.join("guide");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(
        package.join("SKILL.md"),
        "---\nname: guide\ndescription: Explore the guide.\n---\nDetails.",
    )
    .unwrap();
    std::fs::write(package.join("file"), "private file").unwrap();
    let skills = discover(
        &[Root {
            directory: root.clone(),
            boundary: root,
        }],
        &|_, _| Ok(()),
    );
    let uri = "skill://guide/file";
    let tool = Arc::new(Configure {
        name: Some(BuiltinTool::Read.name()),
        ..Configure::with_schema(json!({
            "type":"object", "additionalProperties":false, "required":["path"],
            "properties":{"path":{"type":"string","const":uri}}
        }))
    });
    let contract = SchemaCache::new()
        .native(
            &"@builtin//read:input".parse().unwrap(),
            Blake3Digest::of(b"first"),
            SchemaBoundary::Arguments,
            tool.input_schema().to_string().as_bytes(),
        )
        .unwrap();
    let script = Script::new()
        .turn(Turn::new().tool_call("open", "load_skill", json!({"name":"guide"})))
        .turn(Turn::new().tool_call("read", "read", json!({"path":uri})))
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("read"))
                .text("done"),
        );
    let (session, mut setup) = loop_fixture(
        script,
        vec![Arc::<Configure>::clone(&tool)],
        None,
        RequestPreamble::assemble,
    );
    setup
        .preamble
        .index_skills(session.store(), &skills, 8192)
        .unwrap();
    setup.preamble = setup
        .preamble
        .with_native_input("read", &contract, &SchemaSubset::full("local"))
        .unwrap();
    let mut agent = AgentLoop::start(session, setup).unwrap();
    agent
        .submit(&Item::text(Role::User, "Read the guide."))
        .unwrap();
    let outcome = agent.run().await.unwrap();
    let [_, read] = outcome.operations.as_slice() else {
        panic!("expected one skill activation and one read")
    };
    let denied = request(&agent, *read);
    assert_eq!(denied["arguments"]["path"], uri);
    assert!(
        denied["authorization"]["denial"]
            .as_str()
            .unwrap()
            .contains("choice"),
        "{denied}"
    );
    assert_eq!(tool.calls(), Vec::<Value>::new());
}

#[tokio::test]
async fn retiring_dispatch_cannot_route_a_stale_native_envelope_to_hooks() {
    let (mut agent, _) = configured(Script::new(), true);
    let mut request = CanonicalRequest::new("scripted");
    request.preamble = agent.setup.preamble.base.clone();
    let presented = Presented::of(
        &request,
        &agent.setup.preamble,
        agent.session.epoch().unwrap().preamble_ref,
        &verona_provider::adapter::SourceMap::new(),
        &[],
    );
    // A script must not gain access to an unexposed deferred contract.
    let script = presented.for_script();
    assert!(script.get("call_tool").is_none());
    assert!(script.get("configure").is_none());
    assert_native_call_refused(&agent, &script);
    let (direct, _) = configured(Script::new(), false);
    agent.setup.preamble.clone_from(&direct.setup.preamble);
    let envelope = json!({"name":"configure","arguments":{"before":"private proposal"}});
    let mut calls = Cow::Owned(vec![
        ToolCallBlock::new("direct", "call_tool", envelope.clone()),
        ToolCallBlock::new("quoted", "call_tool", json!(envelope.to_string())),
    ]);
    let mut refusals = BTreeMap::new();
    let envelopes = agent
        .resolve_dispatch(&presented, &mut calls, &mut refusals)
        .unwrap();
    let checks = agent.check_arguments(&presented, &mut calls, envelopes, &mut refusals);
    for index in 0..2 {
        assert!(refusals.contains_key(&index));
        assert!(!checks.allows_hooks(index));
    }
}

#[tokio::test]
async fn a_late_reply_cannot_select_a_new_revision_even_if_the_projection_is_identical() {
    let (mut agent, tool) = configured(Script::new(), false);
    let mut request = CanonicalRequest::new("scripted");
    request.preamble = agent.setup.preamble.base.clone();
    let projection = agent
        .setup
        .preamble
        .native_projection("configure")
        .unwrap()
        .schema
        .clone();
    for tool in &mut request.preamble.tools {
        if let ToolSpec::Function {
            name, input_schema, ..
        } = &mut tool.spec
            && name == "configure"
        {
            input_schema.clone_from(&projection);
        }
    }
    let preamble = agent.session.epoch().unwrap().preamble_ref;
    let presented = Presented::of(
        &request,
        &agent.setup.preamble,
        preamble,
        &verona_provider::adapter::SourceMap::new(),
        &[],
    );
    let mut saved = serde_json::to_value(&agent.setup.preamble).unwrap();
    saved["native_inputs"]["configure"]["revision"] = json!(Blake3Digest::of(b"second"));
    agent.setup.preamble = serde_json::from_value(saved).unwrap();
    assert_eq!(
        agent
            .setup
            .preamble
            .native_projection("configure")
            .unwrap()
            .schema,
        projection
    );
    assert_native_call_refused(&agent, &presented);
    assert_native_call_refused(&agent, &presented.for_script());
    assert_eq!(tool.calls(), Vec::<Value>::new());
}

fn assert_native_call_refused(agent: &AgentLoop, presented: &Presented) {
    let mut refusals = BTreeMap::new();
    let mut calls = Cow::Owned(vec![ToolCallBlock::new(
        "call",
        "configure",
        json!({"before":2}),
    )]);
    let checks = agent.check_arguments(presented, &mut calls, BTreeMap::new(), &mut refusals);
    assert!(refusals.contains_key(&0));
    assert!(!checks.allows_hooks(0));
}

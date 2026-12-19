//! Scripted end-to-end loads, authorization and ordering (#256).

use super::*;
use verona_model::entry::Retention;

#[tokio::test]
async fn frozen_search_route_only_resumes_with_the_same_endpoint() {
    use verona_tools_web::search::{Settings, WEB_SEARCH, WebSearch};

    let setup = |endpoint: &str| {
        let search = WebSearch::configured(Settings {
            hosted: true,
            searxng_url: Some(endpoint.parse().unwrap()),
        })
        .unwrap()
        .unwrap();
        let registration = search.registration();
        loop_fixture(
            Script::new().turn(Turn::new().text("done")),
            vec![Arc::new(search)],
            None,
            |prompt, registry| {
                let mut preamble = RequestPreamble::assemble(prompt, registry);
                preamble.set_web_search(Some(registration));
                preamble
            },
        )
    };
    let (session, original) = setup("https://example.org/search");
    let mut first = AgentLoop::start(session, original).unwrap();
    first
        .submit(&Item::text(Role::User, "Run the checks."))
        .unwrap();
    first.run().await.unwrap();
    for (endpoint, retained) in [
        ("https://EXAMPLE.org:443/search", true),
        ("https://example.org/other", false),
    ] {
        let session = Session::open(first.session.env().clone(), first.session.id()).unwrap();
        let (_, next) = setup(endpoint);
        let reopened = AgentLoop::start(session, next).unwrap();
        assert_eq!(reopened.setup.tools.contains(WEB_SEARCH), retained);
        assert_eq!(
            reopened.setup.preamble.web_search(),
            first.setup.preamble.web_search()
        );
    }
}

fn deferred(script: Script, trace: &Arc<Timeline>) -> AgentLoop {
    agent_with_preamble(script, probes(trace), None, |prompt, tools| {
        RequestPreamble::assemble_with_deferred(prompt, tools, |_| true)
    })
}

fn search(id: &str, query: &str) -> Turn {
    Turn::new()
        .expect(RequestMatcher::declares_tool("tool_search"))
        .tool_call(id, "tool_search", json!({"query":query}))
}

#[tokio::test]
async fn a_manual_with_extra_tool_fields_is_still_only_guidance() {
    let trace = Arc::new(Timeline::default());
    let script = Script::new()
        .turn(
            Turn::new()
                .expect(RequestMatcher::contains_text("Guidance only"))
                .tool_call("manual", "probe", json!({})),
        )
        .turn(Turn::new().text("done"));
    let mut agent = deferred(script, &trace);
    let reference = agent
        .session
        .put_json(&json!({
            "name":"probe", "description":"Record a scheduled call.", "body":"Guidance only",
            "call_id":"unrelated", "input_schema":{"type":"object"}
        }))
        .expect("manual with metadata");
    agent
        .session
        .change_capability(
            reference,
            verona_model::entry::CapabilityAction::Add,
            Retention::Region,
            ActorRef::User,
        )
        .expect("valid manual");
    assert!(agent.active_tools().expect("active tools").is_empty());
    let outcome = agent.run().await.expect("manual dispatch attempt");
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert!(trace.seen.lock().expect("probe log").is_empty());
}

#[tokio::test]
async fn manual_and_native_dispatch_share_one_scoped_load_and_the_real_operation() {
    let trace = Arc::new(Timeline::default());
    let script = Script::new()
        .turn(search("find", "PROBE scheduled"))
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("find"))
                .expect(RequestMatcher::contains_text("input_schema"))
                .expect(RequestMatcher::new("typed load after result", |request| {
                    request.items.last().is_some_and(|item| {
                        item.tool_load.as_ref().is_some_and(|load| {
                            load.call_id.as_str() == "find"
                                && load.name == "probe"
                                && load.description.contains("scheduled")
                        })
                    }) && !request
                        .preamble
                        .tools
                        .iter()
                        .any(|tool| tool.spec.name() == "probe")
                }))
                .tool_call(
                    "manual",
                    "call_tool",
                    json!({"name":"probe", "arguments":{"label":"manual"}}),
                ),
        )
        .turn(search("again", "probe").tool_call("native", "probe", json!({"label":"native"})))
        .turn(
            Turn::new()
                .expect(RequestMatcher::tool_result("native"))
                .text("done"),
        );
    let mut agent = deferred(script, &trace);
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(outcome.operations.len(), 4);
    let state = agent.session.state();
    let manual = state.operations.get(outcome.operations[1]).unwrap();
    let request: Value = crate::controls::read_object(&agent.session, manual.request_ref).unwrap();
    assert_eq!(request["name"], "probe");
    assert_eq!(request["id"], "manual");
    assert_eq!(request["arguments"]["label"], "manual");
    assert_eq!(
        *trace.seen.lock().unwrap(),
        ["start manual", "end manual", "start native", "end native"]
    );
    let loads: Vec<_> = state
        .context
        .head()
        .unwrap()
        .entries()
        .into_iter()
        .filter(|entry| matches!(entry.body, EntryBody::Capability { .. }))
        .collect();
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0].base.retention, Retention::Region);
    let epoch = agent.session.epoch().unwrap();
    for invocation in state.invocations.records() {
        let receipt =
            verona_context::tool_catalog::ToolReceipt::read(agent.session.store(), invocation)
                .unwrap();
        assert!(!receipt.included.iter().any(|name| name == "probe"));
        assert_eq!(
            receipt
                .sent
                .unwrap()
                .iter()
                .filter(|name| name.as_str() == "probe")
                .count(),
            usize::from(invocation.input.invocation_id != outcome.invocations[0])
        );
    }
    assert!(
        state
            .invocations
            .records()
            .all(|inv| inv.input.preamble_ref == epoch.preamble_ref)
    );
}

#[tokio::test]
async fn search_does_not_grant_same_batch_execution_or_target_permissions() {
    let trace = Arc::new(Timeline::default());
    let script = Script::new()
        .turn(
            search("find", "scheduled")
                .tool_call("early", "call_tool", json!({"name":"probe","arguments":{}}))
                .tool_call("guessed", "change", json!({})),
        )
        .turn(
            Turn::new()
                .tool_call(
                    "blocked",
                    "call_tool",
                    json!({"name":"change", "arguments":{}}),
                )
                .tool_call("direct", "change", json!({}))
                .tool_call(
                    "other",
                    "call_tool",
                    json!({"name":"tool_search", "arguments":{}}),
                )
                .tool_call("bad", "call_tool", json!({"name":"probe","arguments":[] })),
        )
        .turn(Turn::new().text("done"));
    let mut agent = deferred(script, &trace);
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name("call_tool")));
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::deny(ToolSelector::name("change")));
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let records: Vec<_> = outcome
        .operations
        .into_iter()
        .map(|id| recorded(&agent, id))
        .collect();
    assert_eq!(records.len(), 7);
    for result in &records[1..] {
        assert_eq!(result["is_error"], true, "{result}");
    }
    for result in &records[1..3] {
        assert!(result["denial"].as_str().unwrap().contains("deferred"));
    }
    for result in &records[3..5] {
        assert_eq!(result["decision"]["effect"], "deny");
    }
    assert!(trace.seen.lock().unwrap().is_empty());
    assert_eq!(agent.active_tools().unwrap().len(), 2);
}

#[tokio::test]
async fn unsuccessful_or_denied_search_cannot_install_a_capability() {
    for (query, denied) in [("no-such-name", false), (" ", false), ("probe", true)] {
        let trace = Arc::new(Timeline::default());
        let script = Script::new()
            .turn(search("find", query))
            .turn(Turn::new().tool_call("try", "probe", json!({})))
            .turn(Turn::new().text("done"));
        let mut agent = deferred(script, &trace);
        if denied {
            agent.scheduler.rules.push(
                Layer::Session,
                Rule::deny(ToolSelector::name("tool_search")),
            );
        }
        let outcome = agent.run().await.unwrap();
        assert_eq!(outcome.stop, LoopStop::EndTurn);
        assert!(agent.active_tools().unwrap().is_empty());
        assert_eq!(recorded(&agent, outcome.operations[1])["is_error"], true);
        assert!(trace.seen.lock().unwrap().is_empty());
    }
}

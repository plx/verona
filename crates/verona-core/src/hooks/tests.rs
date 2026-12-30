//! Real agent-loop hook behavior and cold replay (#261).

mod command;
mod continuation;
mod failure;

use super::*;
use crate::{
    controls::read_object,
    r#loop::{LoopConfig, LoopSetup},
    prepare::{ModelConfig, RequestPreamble},
    session::{Session, SessionEnv},
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use verona_content::item::{Item, Role};
use verona_hooks::{Handler, HandlerError, Outcome, Request};
use verona_model::{
    control::{ApprovalMode, ControlChange, DecisionKind},
    id::ObjectRef,
    operation::OperationState,
};
use verona_permissions::rule::{ArgPattern, Layer, Rule, ToolSelector};
use verona_prompt::system::SystemPrompt;
use verona_provider::adapter::Credentials;
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_testkit::scripted::{Matcher, Script, ScriptedProvider, Turn};
use verona_tools::{
    context::ToolContext,
    meta::ToolMeta,
    registry::{ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    tool::Tool,
};
use verona_types::secret::Secret;

mod http;

#[derive(Default)]
struct Trace {
    seen: Mutex<Vec<Request>>,
    calls: Mutex<Vec<Value>>,
    waiting: tokio::sync::Notify,
}

impl Trace {
    fn hooks(self: &Arc<Self>, bindings: &[(Point, &str)]) -> Registry {
        let mut registry = Registry::default();
        for &(point, name) in bindings {
            registry
                .register(point, name, Arc::<Trace>::clone(self))
                .expect("register hook");
        }
        registry
    }
    fn points(&self) -> Vec<Point> {
        self.seen
            .lock()
            .expect("observations")
            .iter()
            .map(|request| request.event.point())
            .collect()
    }
}

/// A host's own error. The journal records its message and not its cause.
#[derive(Debug, thiserror::Error)]
#[error("local handler unavailable")]
struct Unavailable {
    source: std::io::Error,
}

/// A host's own error that fails to write its message.
#[derive(Debug)]
struct Unprintable;

impl std::fmt::Display for Unprintable {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        panic!("fixture error failed")
    }
}

impl std::error::Error for Unprintable {}

#[async_trait]
impl Handler for Trace {
    async fn run(&self, request: &Request) -> Result<Outcome, HandlerError> {
        self.seen
            .lock()
            .expect("observations")
            .push(request.clone());
        match request.handler.as_str() {
            "block" => Ok(Outcome::Block {
                reason: "Report the fixture outcome first.".into(),
            }),
            "edit" => Ok(Outcome::ModifyInput {
                input: serde_json::Map::from_iter([("label".to_owned(), json!("revised"))]),
            }),
            "combined" | "bad_edit" => {
                let label = if request.handler.as_str() == "combined" {
                    json!("revised")
                } else {
                    json!(42)
                };
                Ok(Outcome::ModifyInputAndAddContext {
                    input: serde_json::Map::from_iter([("label".to_owned(), label)]),
                    text: "context: fixture-private".into(),
                })
            }
            "context" => Ok(Outcome::AddContext {
                text: "Fixture note from the hook.".into(),
            }),
            "failure" => Err(HandlerError::Host(Box::new(Unavailable {
                source: std::io::ErrorKind::ConnectionRefused.into(),
            }))),
            "timeout" => {
                self.waiting.notify_one();
                std::future::pending().await
            }
            "panic" => panic!("fixture handler failed"),
            "bad_error" => Err(HandlerError::Host(Box::new(Unprintable))),
            "bad_reply" => Ok(Outcome::Block { reason: " ".into() }),
            _ => Ok(Outcome::Continue {}),
        }
    }
}

#[async_trait]
impl Tool for Trace {
    fn name(&self) -> &'static str {
        "probe"
    }
    fn description(&self) -> &'static str {
        "Record a fixture call."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"label":{"type":"string"}}})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, _: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        self.calls.lock().expect("tool trace").push(args);
        Ok(ToolResult::text("probe completed"))
    }
}

fn setup(trace: &Arc<Trace>, script: Script) -> LoopSetup {
    let mut tools = ToolRegistry::new();
    tools
        .register(ToolOrigin::Builtin, Arc::<Trace>::clone(trace))
        .expect("probe");
    LoopSetup {
        adapter: Arc::new(ScriptedProvider::new(script)),
        credentials: Credentials::None,
        preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &tools),
        tools: Arc::new(tools),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("scripted")),
    }
    .with_scope_tools()
    .expect("scope tools")
}

async fn agent(trace: &Arc<Trace>, script: Script, bindings: &[(Point, &str)]) -> AgentLoop {
    agent_with_hooks(trace, script, trace.hooks(bindings)).await
}

async fn agent_with_hooks(trace: &Arc<Trace>, script: Script, hooks: Registry) -> AgentLoop {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().expect("journal")),
        Arc::new(MemoryObjectStore::new()),
    );
    let mut agent = AgentLoop::start(Session::create(env).expect("session"), setup(trace, script))
        .expect("start");
    agent.install_hooks(hooks).await.expect("install");
    agent
        .submit(&Item::text(Role::User, "Check the fixture."))
        .expect("submit");
    agent
}

fn call() -> Turn {
    Turn::new().tool_call("one", "probe", json!({"label":"original"}))
}

#[tokio::test]
async fn blocked_call_reaches_the_model_with_its_reason_and_no_tool_effect() {
    let trace = Arc::new(Trace::default());
    let script = Script::new().turn(call()).turn(
        Turn::new()
            .expect(Matcher::tool_result("one"))
            .expect(Matcher::contains_text("Report the fixture outcome first."))
            .expect(Matcher::contains_text("Fixture note from the hook."))
            .text("done"),
    );
    let bindings = [
        (Point::SessionStart, "start"),
        (Point::UserMessage, "context"),
        (Point::BeforeTool, "block"),
        (Point::BeforeTool, "not reached"),
        (Point::AfterTool, "after"),
        (Point::Stop, "stop"),
        (Point::SessionEnd, "failure"),
        (Point::SessionEnd, "cleanup"),
    ];
    let mut agent = agent(&trace, script, &bindings).await;
    assert!(agent.install_hooks(Registry::default()).await.is_err());
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let state = agent.session().state();
    let frozen = &state.invocations.get(outcome.invocations[0]).unwrap().input;
    let context_op = state
        .operations
        .records()
        .find(|op| {
            read_object::<Request>(agent.session(), op.request_ref)
                .is_ok_and(|r| r.handler.as_str() == "context")
        })
        .unwrap();
    assert!(
        frozen
            .included_source_refs
            .contains(&verona_model::refs::SourceRef::Operation {
                operation_id: context_op.id,
            })
    );
    assert_eq!(
        crate::prepare::selected_observations(agent.session(), &frozen.included_source_refs, None),
        verona_permissions::provenance::Observations::Present
    );
    assert!(trace.calls.lock().unwrap().is_empty());
    assert_eq!(
        trace.points(),
        [
            Point::SessionStart,
            Point::UserMessage,
            Point::BeforeTool,
            Point::AfterTool,
            Point::Stop
        ]
    );
    assert!(
        matches!(&trace.seen.lock().unwrap()[3].event, Event::AfterTool {
        state: OperationState::Failed, result: Some(result), ..
    } if result.is_error)
    );
    let id = agent.session().id();
    let env = agent.session().env().clone();
    let before = agent.into_session();
    let reopened = Session::open(env.clone(), id).unwrap();
    assert_eq!(before.state(), reopened.state());
    let mut resumed = AgentLoop::start(reopened, setup(&trace, Script::new())).unwrap();
    resumed.install_hooks(trace.hooks(&bindings)).await.unwrap();
    assert_eq!(trace.points().len(), 5);
    resumed.end_session().await.unwrap();
    resumed.end_session().await.unwrap();
    let cold = Session::open(env, id).unwrap();
    assert_eq!(cold.state(), resumed.session().state());
    assert!(cold.state().session.is_sealed());
    assert_eq!(trace.points()[5..], [Point::SessionEnd, Point::SessionEnd]);
    let records: Vec<_> = cold
        .state()
        .operations
        .records()
        .filter(|op| op.origin_invocation_id.is_none())
        .collect();
    assert_eq!(records.len(), 7);
    assert_eq!(
        records
            .iter()
            .filter(|r| r.state == OperationState::Failed)
            .count(),
        1
    );
    for record in records {
        let request: Request = read_object(&cold, record.request_ref).unwrap();
        assert!(trace.seen.lock().unwrap().contains(&request));
        assert!(record.result_ref.is_some());
    }
}

#[test]
fn hook_actors_require_the_prefix_and_a_nonblank_suffix() {
    assert_eq!(actor_handler(&ActorRef::Harness), None);
    for name in ["", "hook", "other:hook:cleanup", "hook:", "hook: \u{2003}"] {
        let actor = ActorRef::External { name: name.into() };
        assert_eq!(actor_handler(&actor), None);
    }
    let handler = HandlerName::new("hook:cleanup").unwrap();
    assert_eq!(actor_handler(&hook_actor(&handler)), Some(handler));
}

fn record_external_operation(session: &mut Session, actor: &str, request: ObjectRef) {
    use verona_model::operation::OperationRecord;

    let op = OperationRecord::requested(session.next_id(), session.id(), None, None, request);
    let actor = ActorRef::External { name: actor.into() };
    let settled = OperationSettled {
        operation_id: op.id,
        result_ref: None,
    };
    session
        .commit(vec![
            EventDraft::new(
                session.next_id(),
                actor.clone(),
                Payload::OperationRequested(op),
            ),
            EventDraft::new(
                session.next_id(),
                actor,
                Payload::OperationCompleted(settled),
            ),
        ])
        .unwrap();
}

#[tokio::test]
async fn a_blank_name_does_not_hide_a_corrupt_record() {
    let trace = Arc::new(Trace::default());
    let mut agent = agent(&trace, Script::new(), &[(Point::SessionEnd, "cleanup")]).await;
    let request = agent.session.put_json(&json!({"handler":" "})).unwrap();
    record_external_operation(&mut agent.session, "hook:cleanup", request);
    assert!(matches!(
        agent.end_session().await,
        Err(LoopError::Settings(
            crate::controls::SettingsError::Decode { .. }
        ))
    ));
    assert_eq!(trace.points(), Vec::<Point>::new());
}

async fn reopen_for_cleanup(session: &Session, trace: &Arc<Trace>) -> AgentLoop {
    let reopened = Session::open(session.env().clone(), session.id()).unwrap();
    let mut resumed = AgentLoop::start(reopened, setup(trace, Script::new())).unwrap();
    resumed
        .install_hooks(trace.hooks(&[(Point::SessionEnd, "cleanup")]))
        .await
        .unwrap();
    resumed
}

#[tokio::test]
async fn replay_rejects_duplicate_fields_even_with_a_blank_handler() {
    // Storing a JSON map would collapse the repeated field before replay.
    for (field, tail) in [
        (
            "session_id",
            r#""session_id":"<id>","event":{"point":"session_end"}"#,
        ),
        (
            "handler",
            r#""handler":"  ","event":{"point":"session_end"}"#,
        ),
        (
            "reason",
            r#""event":{"point":"stop","reason":"end_turn","reason":"interrupted"}"#,
        ),
    ] {
        let trace = Arc::new(Trace::default());
        let mut session = agent(&trace, Script::new(), &[]).await.into_session();
        let json = format!(r#"{{"handler":"  ","session_id":"<id>","source":null,{tail}}}"#)
            .replace("<id>", &session.id().to_string());
        let request = session
            .put(&verona_types::MediaType::JSON, json.as_bytes())
            .unwrap();
        record_external_operation(&mut session, "hook:cleanup", request);
        let mut resumed = reopen_for_cleanup(&session, &trace).await;
        let result = resumed.end_session().await;
        let Err(LoopError::Settings(crate::controls::SettingsError::Decode { object, source })) =
            result
        else {
            panic!("expected a decode error for repeated {field}, got {result:?}");
        };
        assert_eq!(object, request);
        assert!(
            source
                .to_string()
                .contains(&format!("duplicate field `{field}`"))
        );
        assert_eq!(trace.points(), Vec::<Point>::new());
        assert!(!resumed.session().state().session.is_sealed());
    }
}

#[tokio::test]
async fn replay_keeps_unrelated_external_operations_out_of_end_delivery() {
    let trace = Arc::new(Trace::default());
    let mut session = agent(&trace, Script::new(), &[]).await.into_session();
    for (actor, handler) in [
        ("other", "cleanup"),
        ("hook:", "cleanup"),
        ("hook:cleanup", "other"),
        ("hook:cleanup", "  "),
    ] {
        let request = json!({
            "handler": handler,
            "session_id": session.id(),
            "source": null,
            "event": {"point": "session_end"},
            "unknown": "ignored in older records"
        });
        let request = session.put_json(&request).unwrap();
        record_external_operation(&mut session, actor, request);
    }
    let mut resumed = reopen_for_cleanup(&session, &trace).await;
    resumed.end_session().await.unwrap();
    assert_eq!(trace.points(), [Point::SessionEnd]);
}

#[tokio::test]
async fn resuming_between_end_delivery_and_sealing_does_not_repeat_cleanup() {
    let trace = Arc::new(Trace::default());
    let subscriptions = [(Point::SessionEnd, "  終了:a:b ")];
    let mut original = agent(
        &trace,
        Script::new().turn(Turn::new().text("done")),
        &subscriptions,
    )
    .await;
    original.run().await.unwrap();
    // Interrupt the host precisely between the two journal appends in
    // end_session. The handler's outcome is durable, but the seal is not.
    original.notify(None, &mut Event::SessionEnd).await.unwrap();
    let session = original.into_session();
    let rows = session
        .env()
        .journal
        .read_events(&session.id(), Seq::ZERO)
        .unwrap();
    let requested = rows
        .iter()
        .find(|row| row.kind == verona_model::event::EventKind::OperationRequested)
        .unwrap();
    assert_eq!(
        serde_json::to_string(&requested.actor).unwrap(),
        r#"{"type":"external","name":"hook:  終了:a:b "}"#
    );
    let reopened = Session::open(session.env().clone(), session.id()).unwrap();
    let mut resumed = AgentLoop::start(reopened, setup(&trace, Script::new())).unwrap();
    resumed
        .install_hooks(trace.hooks(&subscriptions))
        .await
        .unwrap();
    resumed.end_session().await.unwrap();
    assert_eq!(trace.points(), [Point::SessionEnd]);
    assert!(resumed.session().state().session.is_sealed());
}

#[tokio::test]
async fn interrupted_end_delivery_requires_reconciliation_and_never_repeats() {
    for outcome in [
        OperationState::Completed,
        OperationState::Failed,
        OperationState::Cancelled,
    ] {
        Box::pin(reconcile_interrupted_end(outcome)).await;
    }
}

async fn reconcile_interrupted_end(outcome: OperationState) {
    let trace = Arc::new(Trace::default());
    let bindings = [
        (Point::SessionEnd, "timeout"),
        (Point::SessionEnd, "cleanup"),
    ];
    let mut original = agent(
        &trace,
        Script::new().turn(Turn::new().text("done")),
        &bindings,
    )
    .await;
    original.run().await.unwrap();
    tokio::select! {
        () = trace.waiting.notified() => {}
        result = original.end_session() => panic!("end handler should be pending: {result:?}"),
    }
    let id = original
        .session()
        .state()
        .operations
        .outstanding()
        .next()
        .unwrap()
        .id;
    let mut resumed = if outcome == OperationState::Completed {
        original
    } else {
        let session = original.into_session();
        let mut reopened = Session::open(session.env().clone(), session.id()).unwrap();
        if outcome == OperationState::Cancelled {
            crate::recovery::reconcile(&mut reopened).unwrap();
        }
        let mut resumed = AgentLoop::start(reopened, setup(&trace, Script::new())).unwrap();
        resumed.install_hooks(trace.hooks(&bindings)).await.unwrap();
        resumed
    };
    assert!(
        matches!(resumed.end_session().await,Err(LoopError::InterruptedEndHandler { operation_id, handler }) if operation_id == id && handler.as_str() == "timeout")
    );
    assert_eq!(
        resumed.session().state().operations.get(id).unwrap().state,
        OperationState::Unknown
    );
    assert_eq!(trace.points(), [Point::SessionEnd]);
    let head = resumed.session().head();
    assert!(resumed.end_session().await.is_err());
    assert!(
        resumed
            .reconcile_end_handler(id, OperationState::Unknown)
            .is_err()
    );
    assert_eq!(resumed.session().head(), head);
    resumed.reconcile_end_handler(id, outcome).unwrap();
    assert!(resumed.reconcile_end_handler(id, outcome).is_err());
    resumed.end_session().await.unwrap();
    resumed.end_session().await.unwrap();
    let session = resumed.into_session();
    let replay = Session::open(session.env().clone(), session.id()).unwrap();
    assert!(replay.state().session.is_sealed());
    assert_eq!(replay.state().operations.get(id).unwrap().state, outcome);
    assert_eq!(trace.points(), [Point::SessionEnd, Point::SessionEnd]);
    assert_eq!(trace.seen.lock().unwrap()[1].handler.as_str(), "cleanup");
}

#[tokio::test]
async fn shutdown_cannot_settle_an_unrelated_unknown_operation() {
    let trace = Arc::new(Trace::default());
    let mut original = agent(&trace, Script::new(), &[(Point::UserMessage, "timeout")]).await;
    tokio::select! {
        () = trace.waiting.notified() => {}
        result = original.run() => panic!("message handler should be pending: {result:?}"),
    }
    let mut session = original.into_session();
    crate::recovery::reconcile(&mut session).unwrap();
    let id = session.state().operations.outstanding().next().unwrap().id;
    let mut resumed = AgentLoop::start(session, setup(&trace, Script::new())).unwrap();
    assert!(
        resumed
            .reconcile_end_handler(id, OperationState::Completed)
            .is_err()
    );
    assert!(matches!(
        resumed.end_session().await,
        Err(LoopError::HookLifecycle(_))
    ));
    assert_eq!(
        resumed.session().state().operations.get(id).unwrap().state,
        OperationState::Unknown
    );
    assert!(!resumed.session().state().session.is_sealed());
}

#[tokio::test]
async fn active_observations_service_input_and_interrupts_before_their_timeout() {
    for point in [
        Point::UserMessage,
        Point::AfterTool,
        Point::ScopeEnter,
        Point::ScopeClose,
    ] {
        let trace = Arc::new(Trace::default());
        let script = if matches!(point, Point::ScopeEnter | Point::ScopeClose) {
            scope_script()
        } else {
            Script::new().turn(call())
        };
        let mut agent = agent(&trace, script, &[(point, "timeout")]).await;
        allow_scopes(&mut agent);
        agent.scheduler.timeout = std::time::Duration::from_secs(60);
        agent
            .scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name("probe")));
        let steering = agent.steering();
        let (result, receipt) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(agent.run(), async {
                trace.waiting.notified().await;
                let receipt = steering
                    .send(Item::text(Role::User, "More evidence"), None)
                    .await
                    .unwrap();
                steering.interrupt(None).await.unwrap();
                receipt
            })
        })
        .await
        .expect("steering should complete before the hook deadline");
        assert_eq!(result.unwrap().stop, LoopStop::Interrupted);
        let state = agent.session().state();
        assert!(state.inbox.get(receipt).is_some());
        assert_eq!(trace.points(), [point]);
        assert_eq!(
            trace.calls.lock().unwrap().len(),
            usize::from(point == Point::AfterTool)
        );
        assert!(
            state.operations.records().any(
                |op| op.origin_invocation_id.is_none() && op.state == OperationState::Cancelled
            )
        );
        assert!(state.operations.outstanding().next().is_none());
    }
}

#[tokio::test]
async fn stale_writer_cannot_deliver_hooks_or_mark_another_writers_input_observed() {
    let trace = Arc::new(Trace::default());
    let mut agent = agent(
        &trace,
        Script::new().turn(Turn::new().text("done")),
        &[(Point::UserMessage, "input")],
    )
    .await;
    let mut other = Session::open(agent.session().env().clone(), agent.session().id()).unwrap();
    other
        .receive_user_message(&Item::text(Role::User, "Newer input"))
        .unwrap();
    let err = agent.run().await.unwrap_err();
    assert!(err.is_head_conflict());
    assert_eq!(trace.points(), Vec::<Point>::new());
    agent.session_mut().catch_up().unwrap();
    agent.run().await.unwrap();
    assert_eq!(trace.points(), [Point::UserMessage, Point::UserMessage]);
}

#[tokio::test]
async fn combined_context_is_redacted_and_the_last_edit_is_checked_before_dispatch() {
    for (handler, expected) in [
        ("combined", "probe completed"),
        ("bad_edit", "Hook bad_edit changed the tool arguments."),
    ] {
        let trace = Arc::new(Trace::default());
        let script = Script::new().turn(call()).turn(
            Turn::new()
                .expect(Matcher::tool_result("one"))
                .expect(Matcher::contains_text("context: [REDACTED]"))
                .expect(Matcher::contains_text(expected))
                .text("done"),
        );
        let mut agent = agent(&trace, script, &[(Point::BeforeTool, handler)]).await;
        assert!(
            agent
                .scheduler
                .secrets
                .add_credential(&Secret::new("fixture-private"))
        );
        let run = agent.run().await.unwrap();
        assert_eq!(run.stop, LoopStop::EndTurn);
        let session = agent.session();
        let cold = Session::open(session.env().clone(), session.id()).unwrap();
        let outcome = cold
            .state()
            .operations
            .records()
            .find_map(|operation| read_object::<Outcome>(&cold, operation.result_ref?).ok())
            .expect("recorded hook");
        let Outcome::ModifyInputAndAddContext { input, text } = outcome else {
            panic!("lost the combined hook response");
        };
        assert_eq!(text, "context: [REDACTED]");
        let calls = trace.calls.lock().unwrap();
        if handler == "combined" {
            assert_eq!(input["label"], "revised");
            assert_eq!(*calls, [json!({"label":"revised"})]);
        } else {
            assert_eq!(input["label"], 42);
            assert!(calls.is_empty());
        }
    }
}

#[tokio::test]
async fn edits_reach_later_handlers_and_still_require_normal_authorization() {
    for denied in [false, true] {
        let trace = Arc::new(Trace::default());
        let script = Script::new()
            .turn(call())
            .turn(Turn::new().expect(Matcher::tool_result("one")).text("done"));
        let mut agent = agent(
            &trace,
            script,
            &[(Point::BeforeTool, "edit"), (Point::BeforeTool, "inspect")],
        )
        .await;
        if denied {
            agent.scheduler.rules.push(
                Layer::Session,
                Rule::deny(ToolSelector::name("probe"))
                    .with_arg(ArgPattern::field("label", "revised")),
            );
        }
        let outcome = agent.run().await.unwrap();
        let op = agent
            .session()
            .state()
            .operations
            .get(outcome.operations[0])
            .unwrap();
        assert_eq!(op.state == OperationState::Failed, denied);
        let events = trace.seen.lock().unwrap();
        for (i, label) in ["original", "revised"].iter().enumerate() {
            let Event::BeforeTool { call, .. } = &events[i].event else {
                panic!("unexpected point")
            };
            assert_eq!(call.arguments["label"], *label);
        }
        let calls = trace.calls.lock().unwrap();
        if denied {
            assert!(calls.is_empty());
        } else {
            assert_eq!(*calls, [json!({"label":"revised"})]);
        }
    }
}

#[tokio::test]
async fn interruption_settles_the_in_flight_handler_and_never_dispatches_the_tool() {
    let trace = Arc::new(Trace::default());
    let script = Script::new().turn(call());
    let mut agent = agent(
        &trace,
        script,
        &[(Point::BeforeTool, "timeout"), (Point::Stop, "stop")],
    )
    .await;
    let steering = agent.steering();
    let (run, _) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(agent.run(), async {
            trace.waiting.notified().await;
            steering.interrupt(None).await.unwrap()
        })
    })
    .await
    .unwrap();
    assert_eq!(run.unwrap().stop, LoopStop::Interrupted);
    assert_eq!(trace.points(), [Point::BeforeTool, Point::Stop]);
    assert!(trace.calls.lock().unwrap().is_empty());
    assert_eq!(
        recorded_results(&agent)[0],
        json!({"error": "handler interrupted"})
    );
    assert!(
        agent.session().state().operations.records().any(|op| {
            op.origin_invocation_id.is_none() && op.state == OperationState::Cancelled
        })
    );
    assert!(
        agent
            .session()
            .state()
            .operations
            .outstanding()
            .next()
            .is_none()
    );
}

/// What the journal holds for each hook run, in order. Unlike a tool call, a
/// hook run has no originating invocation.
fn recorded_results(agent: &AgentLoop) -> Vec<Value> {
    agent
        .session()
        .state()
        .operations
        .records()
        .filter(|record| record.origin_invocation_id.is_none())
        .map(|record| read_object(agent.session(), record.result_ref.unwrap()).unwrap())
        .collect()
}

#[tokio::test]
async fn failures_do_not_dispatch_the_proposal_or_change_the_final_stop() {
    for (handler, recorded) in [
        ("failure", "local handler unavailable"),
        ("timeout", "handler timed out"),
        ("panic", "handler panicked"),
        ("bad_error", "handler panicked"),
        ("bad_reply", "empty hook block reason"),
    ] {
        let trace = Arc::new(Trace::default());
        let script = Script::new().turn(call()).turn(
            Turn::new()
                .expect(Matcher::contains_text("failed before dispatch"))
                .text("done"),
        );
        let mut agent = agent(
            &trace,
            script,
            &[(Point::BeforeTool, handler), (Point::Stop, "block")],
        )
        .await;
        agent.scheduler.timeout = std::time::Duration::from_millis(50);
        assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
        assert!(trace.calls.lock().unwrap().is_empty());
        assert_eq!(trace.points(), [Point::BeforeTool, Point::Stop]);
        assert!(
            agent
                .session()
                .state()
                .operations
                .records()
                .all(|r| r.state == OperationState::Failed)
        );
        assert_eq!(
            recorded_results(&agent),
            [
                json!({"error": recorded}),
                json!({"error": "only a proposed tool can be blocked or edited"}),
            ]
        );
    }
}

fn scope_script() -> Script {
    Script::new()
        .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Inspect fixture"})))
        .turn(Turn::new().tool_call("close", "scope_finish", json!({"narrative":"Verified"})))
        .turn(Turn::new().text("done"))
}

fn allow_scopes(agent: &mut AgentLoop) {
    for name in ["scope_enter", "scope_finish"] {
        agent
            .scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
    agent
        .session
        .commit(vec![EventDraft::new(
            agent.session.next_id(),
            ActorRef::User,
            Payload::ControlChanged(ControlChange::ApprovalMode {
                decision: DecisionKind::LifecycleProposal,
                mode: ApprovalMode::AcceptAll,
            }),
        )])
        .unwrap();
}

#[tokio::test]
async fn transitions_deliver_each_scope_attempt_once_in_order() {
    let trace = Arc::new(Trace::default());
    let mut agent = agent(
        &trace,
        scope_script(),
        &[(Point::ScopeEnter, "enter"), (Point::ScopeClose, "close")],
    )
    .await;
    allow_scopes(&mut agent);
    agent.run().await.unwrap();
    assert_eq!(trace.points(), [Point::ScopeEnter, Point::ScopeClose]);
    let events = trace.seen.lock().unwrap();
    assert!(matches!((&events[0].event, &events[1].event),
        (Event::ScopeEnter { attempt_id:a,.. }, Event::ScopeClose { attempt_id:b,.. }) if a==b));
}

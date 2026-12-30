//! Command-hook decisions across the engine, scheduler and model boundary (#276).

use super::*;
use std::time::Duration;
use verona_exec::process::CommandSpec;
use verona_hooks::command::CommandHook;

fn fixture(case: &str) -> Registry {
    let command = CommandSpec::program(
        "python3",
        [
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../verona-hooks/tests/fixtures/claude_command.py"
            ),
            case,
        ],
    )
    .timeout(Duration::from_secs(10));
    let mut hooks = Registry::default();
    hooks
        .register(
            Point::BeforeTool,
            "report",
            Arc::new(CommandHook::new(command).unwrap()),
        )
        .unwrap();
    hooks
}

fn script(feedback: &str) -> Script {
    Script::new().turn(call()).turn(
        Turn::new()
            .expect(Matcher::tool_result("one"))
            .expect(Matcher::contains_text(feedback))
            .text("done"),
    )
}

#[tokio::test]
async fn json_and_exit_status_refusals_reach_the_model_before_dispatch() {
    for (case, feedback) in [
        ("deny", "Prepare a summary first."),
        ("exit2", "Wait for a summary."),
        ("bad", "failed before dispatch"),
    ] {
        let trace = Arc::new(Trace::default());
        let mut agent = agent_with_hooks(&trace, script(feedback), fixture(case)).await;
        assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
        assert!(trace.calls.lock().unwrap().is_empty());
        let hook = agent
            .session()
            .state()
            .operations
            .records()
            .find(|op| op.origin_invocation_id.is_none())
            .unwrap();
        assert_eq!(hook.state == OperationState::Failed, case == "bad");
    }
}

#[tokio::test]
async fn edited_arguments_still_need_permission_and_context_reaches_the_next_call() {
    for denied in [false, true] {
        let trace = Arc::new(Trace::default());
        let mut agent =
            agent_with_hooks(&trace, script("A summary is ready."), fixture("edit")).await;
        if denied {
            agent.scheduler.rules.push(
                Layer::Session,
                Rule::deny(ToolSelector::name("probe"))
                    .with_arg(ArgPattern::field("label", "revised")),
            );
        }
        let outcome = agent.run().await.unwrap();
        let session = agent.session();
        let hook = session
            .state()
            .operations
            .records()
            .find(|op| op.origin_invocation_id.is_none())
            .unwrap();
        let frozen = &session
            .state()
            .invocations
            .get(outcome.invocations[1])
            .unwrap()
            .input;
        assert!(
            frozen
                .included_source_refs
                .contains(&verona_model::refs::SourceRef::Operation {
                    operation_id: hook.id,
                })
        );
        let calls = trace.calls.lock().unwrap();
        if denied {
            assert!(calls.is_empty());
        } else {
            assert_eq!(*calls, [json!({"label":"revised"})]);
        }
    }
}

/// Runs a turn with `first` at each point where a hook only observes. Then
/// reopens the session, runs another turn with `second` and ends the session.
/// Returns the state of each hook run and what the model was sent.
#[cfg(unix)]
async fn two_turns(
    first: Arc<dyn Handler>,
    second: Arc<dyn Handler>,
) -> (Vec<OperationState>, Vec<Value>) {
    let hooks = |handler: Arc<dyn Handler>| {
        let mut hooks = Registry::default();
        for point in [
            Point::SessionStart,
            Point::UserMessage,
            Point::AfterTool,
            Point::Stop,
            Point::SessionEnd,
        ] {
            hooks
                .register(point, "report", Arc::clone(&handler))
                .unwrap();
        }
        hooks
    };
    let trace = Arc::new(Trace::default());
    let provider = Arc::new(ScriptedProvider::new(
        Script::new()
            .turn(call())
            .turn(Turn::new().text("done"))
            .turn(Turn::new().text("done again")),
    ));
    let setup = || {
        let mut setup = setup(&trace, Script::new());
        setup.adapter = Arc::<ScriptedProvider>::clone(&provider);
        setup
    };
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    );
    let session = Session::create(env.clone()).unwrap();
    let id = session.id();
    let mut agent = AgentLoop::start(session, setup()).unwrap();
    agent.install_hooks(hooks(first)).await.unwrap();
    for text in ["Check the fixture.", "Check it again."] {
        agent.submit(&Item::text(Role::User, text)).unwrap();
        let run = agent.run().await.unwrap();
        assert_eq!(run.stop, LoopStop::EndTurn);
        let before = agent.into_session();
        let reopened = Session::open(env.clone(), id).unwrap();
        assert_eq!(before.state(), reopened.state());
        agent = AgentLoop::start(reopened, setup()).unwrap();
        agent
            .install_hooks(hooks(Arc::clone(&second)))
            .await
            .unwrap();
    }
    agent.end_session().await.unwrap();
    assert_eq!(*trace.calls.lock().unwrap(), [json!({"label":"original"})]);
    provider.assert_finished();
    let states = agent
        .session()
        .state()
        .operations
        .records()
        .filter(|op| op.origin_invocation_id.is_none())
        .map(|op| op.state)
        .collect();
    let requests = provider
        .canonical_requests()
        .iter()
        .map(|request| {
            let mut items = serde_json::to_value(&request.items).unwrap();
            // Each session makes its own entry ids.
            for item in items.as_array_mut().unwrap() {
                assert!(item.as_object_mut().unwrap().remove("source").is_some());
            }
            items
        })
        .collect();
    (states, requests)
}

/// Before #1366 the journal recorded such a run as completed, with the outcome
/// `continue`. That is what a handler that only continues records.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_observer_changes_neither_the_turn_nor_how_an_old_session_resumes() {
    let failing: Arc<dyn Handler> = Arc::new(
        CommandHook::new(
            CommandSpec::shell("echo Leave this out.; exit 1").timeout(Duration::from_secs(20)),
        )
        .unwrap(),
    );
    let (old, expected) = two_turns(Arc::new(Trace::default()), Arc::clone(&failing)).await;
    let (new, requests) = two_turns(Arc::clone(&failing), failing).await;
    // The first turn has a hook run at the start, the message, the tool and
    // the stop. The second has the message and the stop, and then the end.
    let (completed, failed) = (OperationState::Completed, OperationState::Failed);
    assert_eq!(old, [vec![completed; 4], vec![failed; 3]].concat());
    assert_eq!(new, [failed; 7]);
    assert_eq!(expected.len(), 3);
    assert_eq!(requests, expected);
}

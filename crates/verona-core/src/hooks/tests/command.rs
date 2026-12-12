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

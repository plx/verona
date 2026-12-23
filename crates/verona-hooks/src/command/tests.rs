//! Event mapping, command process boundaries and decision precedence (#276).

use proptest::prelude::*;
use serde_json::{Value, json};
use verona_content::{
    block::ToolCallBlock,
    item::{Item, Role},
};
use verona_model::{
    id::{IdGen, SequentialIdGen},
    operation::OperationState,
};
use verona_tools::result::ToolResult;

use super::*;
use crate::{Event, Stop};

fn request(event: Event) -> Request {
    Request {
        handler: "fixture".parse().unwrap(),
        session_id: SequentialIdGen::default().next_id(),
        source: None,
        event,
    }
}

fn before() -> Event {
    Event::BeforeTool {
        invocation_id: SequentialIdGen::default().next_id(),
        call: ToolCallBlock::new("one", "probe", json!({"label":"original"})),
    }
}

fn after(state: OperationState, result: Option<ToolResult>) -> Event {
    let Event::BeforeTool {
        invocation_id,
        call,
    } = before()
    else {
        unreachable!()
    };
    Event::AfterTool {
        invocation_id,
        operation_id: SequentialIdGen::default().next_id(),
        call,
        state,
        result: result.map(Box::new),
    }
}

fn input(event: Event, name: &str) -> Value {
    let point = event.point();
    let (kind, bytes) = input::encode(&request(event), Some(Path::new("/fixtures"))).unwrap();
    let payload: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(kind.point(), point);
    assert_eq!(bytes.last(), Some(&b'\n'));
    assert_eq!(payload["hook_event_name"], name);
    assert_eq!(payload["cwd"], "/fixtures");
    payload
}

#[test]
fn input_carries_the_observed_event_and_its_data() {
    let ids = SequentialIdGen::default();
    let message = Event::UserMessage {
        message_id: ids.next_id(),
        item: Item::text(Role::User, "line one\nline two"),
    };
    assert_eq!(
        input(Event::SessionStart, "SessionStart")["source"],
        "startup"
    );
    assert_eq!(input(Event::SessionEnd, "SessionEnd")["reason"], "other");
    assert_eq!(
        input(message, "UserPromptSubmit")["prompt"],
        "line one\nline two"
    );
    assert_eq!(
        input(before(), "PreToolUse")["tool_input"],
        json!({"label":"original"})
    );
    let mut structured = ToolResult::text("short");
    structured.structured = Some(json!({"answer": 23}));
    for (result, response) in [
        (structured, json!({"answer":23})),
        (ToolResult::text("ok"), json!("ok")),
    ] {
        let payload = input(
            after(OperationState::Completed, Some(result)),
            "PostToolUse",
        );
        assert_eq!(payload["tool_response"], response);
        assert_eq!(payload["tool_use_id"], "one");
    }
    let error = input(
        after(OperationState::Failed, Some(ToolResult::error("failed"))),
        "PostToolUseFailure",
    );
    assert_eq!(error["error"], "failed");
    assert_eq!(error["is_interrupt"], false);
    let cancelled = input(after(OperationState::Cancelled, None), "PostToolUseFailure");
    assert_eq!(cancelled["is_interrupt"], true);
    assert_eq!(
        input(
            Event::Stop {
                reason: Stop::EndTurn,
                continuations: 0,
                remaining: 1,
            },
            "Stop"
        )["stop_hook_active"],
        false
    );
    for event in [
        Event::ScopeEnter {
            scope_id: ids.next_id(),
            attempt_id: ids.next_id(),
        },
        Event::ScopeClose {
            scope_id: ids.next_id(),
            attempt_id: ids.next_id(),
        },
    ] {
        assert!(CommandEvent::from_event(&event).is_none());
    }
}

#[test]
fn stop_replies_respect_explicit_termination_and_pass_feedback() {
    let stop = CommandEvent::Stop;
    let reply = json!({"decision":"block", "reason":"please verify"}).to_string();
    let context =
        json!({"hookSpecificOutput":{"hookEventName":"Stop", "additionalContext":"please verify"}})
            .to_string();
    for (code, stdout, stderr) in [
        (0, reply.as_str(), ""),
        (0, context.as_str(), ""),
        (2, "", "please verify"),
    ] {
        assert_eq!(
            output::decode(stop, code, stdout, stderr).unwrap(),
            Outcome::RequireContinuation {
                reason: "please verify".into()
            }
        );
    }
    assert!(output::decode(stop, 0, r#"{"decision":"block"}"#, "").is_err());
    assert_eq!(
        output::decode(stop, 2, r#"{"continue":false}"#, "").unwrap(),
        Outcome::Continue {}
    );
}

fn spec(case: &str) -> CommandSpec {
    CommandSpec::program(
        "python3",
        [
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/claude_command.py"
            ),
            case,
        ],
    )
    .cwd(env!("CARGO_MANIFEST_DIR"))
}

#[tokio::test]
async fn plain_startup_stdout_contributes_context_and_only_explicit_env_is_configured() {
    let command = spec("startup")
        .env("START_NOTE", "Start with the report.")
        .timeout(Duration::from_secs(10));
    let hook = CommandHook::new(command).unwrap();
    assert!(hook.command.env_clear);
    assert!(!format!("{hook:?}").contains("report"));
    assert_eq!(
        hook.run(&request(Event::SessionStart)).await.unwrap(),
        Outcome::AddContext {
            text: "Start with the report.".into(),
        }
    );
}

#[tokio::test]
async fn limits_are_mandatory_and_partial_output_is_never_accepted() {
    assert!(matches!(
        CommandHook::new(spec("bad")),
        Err(SetupError::NoTimeout(HandlerKind::Command))
    ));
    for limit in [Duration::ZERO, Duration::MAX] {
        assert!(matches!(
            CommandHook::new(spec("bad").timeout(limit)),
            Err(SetupError::Timeout(HandlerKind::Command))
        ));
    }
    for (case, timeout, diagnostic) in [
        ("timeout", Duration::from_millis(200), "timed out"),
        ("large", Duration::from_secs(10), "byte limit"),
        ("bad", Duration::from_secs(10), "invalid command hook JSON"),
    ] {
        let hook = CommandHook::new(spec(case).timeout(timeout)).unwrap();
        let err = hook.run(&request(before())).await.unwrap_err();
        assert!(err.to_string().contains(diagnostic), "{err}");
    }
}

#[test]
fn decisions_apply_only_to_the_matching_event() {
    let pre = CommandEvent::PreToolUse;
    let post = CommandEvent::PostToolUse;
    let decision = |name: &str| {
        json!({"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":name}})
            .to_string()
    };
    assert!(output::decode(post, 0, &decision("allow"), "").is_err());
    assert!(output::decode(pre, 0, &decision("unknown"), "").is_err());
    assert_eq!(
        output::decode(pre, 0, &decision("allow"), "").unwrap(),
        Outcome::Continue {}
    );
    assert_eq!(
        output::decode(pre, 1, "ordinary diagnostics", "").unwrap(),
        Outcome::Continue {}
    );
    for reply in [
        decision("deny"),
        decision("ask"),
        decision("defer"),
        json!({"decision":"block"}).to_string(),
        json!({"continue":false}).to_string(),
    ] {
        assert!(matches!(
            output::decode(pre, 0, &reply, ""),
            Ok(Outcome::Block { .. })
        ));
    }
    let blocked = r#"{"decision":"block","reason":"JSON refusal"}"#;
    assert_eq!(
        output::decode(pre, 2, blocked, "stderr").unwrap(),
        Outcome::Block {
            reason: "JSON refusal".into()
        }
    );
    assert_eq!(
        output::decode(post, 2, "", "feedback").unwrap(),
        Outcome::AddContext {
            text: "feedback".into()
        }
    );
}

proptest! {
    #[test]
    fn exit_two_always_blocks_a_proposal(stdout in ".{0,100}", stderr in ".{0,100}") {
        let outcome = output::decode(CommandEvent::PreToolUse,2,&stdout,&stderr).unwrap();
        prop_assert!(outcome.validate(crate::Point::BeforeTool).is_ok());
        let blocked = matches!(outcome, Outcome::Block { .. });
        prop_assert!(blocked);
    }
}

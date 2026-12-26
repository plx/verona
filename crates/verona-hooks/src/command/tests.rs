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
use crate::{Event, Point, Stop};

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
        panic!("`before` gives a `BeforeTool` event")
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

/// What `python3`, `dash` and `perl` write when the script does not exist, and
/// one text in capitals. The line of `perl` is cut before its second text, so
/// that each text also counts alone.
const MISSING: [&str; 4] = [
    "python3: can't open file '/hooks/stop.py': [Errno 2] No such file or directory",
    "sh: 0: cannot open stop.sh: No such file",
    "Can't open perl script \"stop.pl\"",
    "NO SUCH FILE",
];

#[test]
fn a_stop_command_without_its_script_fails_and_does_not_ask_for_a_turn() {
    for stderr in MISSING {
        for stdout in ["", " \n"] {
            let run = output::decode(CommandEvent::Stop, 2, stdout, stderr);
            assert!(
                matches!(run, Err(HandlerError::MissingScript)),
                "{stdout:?} {stderr:?}: {run:?}"
            );
        }
    }
}

#[test]
fn a_stop_command_that_refuses_with_exit_2_asks_for_a_turn() {
    let reply = json!({"decision":"block", "reason":"No such file: notes.md"}).to_string();
    for (stdout, stderr, reason) in [
        ("", "Add the file first.", "Add the file first."),
        ("", "", "Command hook refused the action."),
        // Anything on stdout shows that a script ran.
        (&reply, MISSING[0], "No such file: notes.md"),
        ("{}", MISSING[0], MISSING[0]),
        ("{not JSON}", MISSING[0], MISSING[0]),
        ("Checked.", MISSING[0], MISSING[0]),
    ] {
        assert_eq!(
            output::decode(CommandEvent::Stop, 2, stdout, stderr).unwrap(),
            Outcome::RequireContinuation {
                reason: reason.into()
            },
            "{stdout:?} {stderr:?}"
        );
    }
}

/// Of these events, Claude Code has the exception only at `UserPromptSubmit`,
/// for the hook of a plugin. There the run already fails.
#[test]
fn exit_2_without_a_script_keeps_its_meaning_at_the_other_events() {
    for stderr in MISSING {
        let decode = |event| output::decode(event, 2, "", stderr);
        assert_eq!(
            decode(CommandEvent::PreToolUse).unwrap(),
            Outcome::Block {
                reason: stderr.into()
            }
        );
        for event in [CommandEvent::PostToolUse, CommandEvent::PostToolUseFailure] {
            assert_eq!(
                decode(event).unwrap(),
                Outcome::AddContext {
                    text: stderr.into()
                }
            );
        }
        for event in [
            CommandEvent::SessionStart,
            CommandEvent::UserPromptSubmit,
            CommandEvent::SessionEnd,
        ] {
            assert!(matches!(decode(event), Err(HandlerError::Observed)));
        }
    }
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

/// Each event that a command can observe, with the outcome of a reply that
/// adds "Keep this." to it.
#[cfg(unix)]
fn observed() -> Vec<(CommandEvent, Event, Outcome)> {
    let text = || Outcome::AddContext {
        text: "Keep this.".into(),
    };
    let message = Event::UserMessage {
        message_id: SequentialIdGen::default().next_id(),
        item: Item::text(Role::User, "Check the fixture."),
    };
    let ok = after(OperationState::Completed, Some(ToolResult::text("ok")));
    let failed = after(OperationState::Failed, Some(ToolResult::error("failed")));
    let stop = Event::Stop {
        reason: Stop::EndTurn,
        continuations: 0,
        remaining: 1,
    };
    let again = Outcome::RequireContinuation {
        reason: "Keep this.".into(),
    };
    vec![
        (CommandEvent::SessionStart, Event::SessionStart, text()),
        (CommandEvent::UserPromptSubmit, message, text()),
        (CommandEvent::PostToolUse, ok, text()),
        (CommandEvent::PostToolUseFailure, failed, text()),
        (CommandEvent::Stop, stop, again),
    ]
}

#[cfg(unix)]
fn exits(line: &str, stdout: &str) -> CommandHook {
    let command = CommandSpec::shell(line)
        .env("STDOUT", stdout)
        .timeout(Duration::from_secs(20));
    CommandHook::new(command).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn an_observer_that_exits_unsuccessfully_fails_unless_it_replies_with_json() {
    let mut events = observed();
    // Context cannot be added to a session that ends, so only its failure and
    // its empty reply count.
    events.push((
        CommandEvent::SessionEnd,
        Event::SessionEnd,
        Outcome::Continue {},
    ));
    for (name, event, answer) in events {
        let point = event.point();
        let request = request(event);
        for status in [1, 126, 127] {
            let line = format!("printf %s \"$STDOUT\"; exit {status}");
            for stdout in ["", "Do not keep this.", r#"["Do not keep this."]"#] {
                let run = exits(&line, stdout).run(&request).await;
                assert!(
                    matches!(
                        run,
                        Err(HandlerError::ExitCode { point: at, code })
                            if at == point && code == status
                    ),
                    "{name:?} {status} {stdout:?}: {run:?}"
                );
            }
            // Claude Code lets the JSON fields alone decide.
            assert_eq!(
                exits(&line, "{}").run(&request).await.unwrap(),
                Outcome::Continue {},
                "{name:?} {status}"
            );
            let run = exits(&line, "{Do not keep this.}").run(&request).await;
            assert!(matches!(run, Err(HandlerError::CommandReply(_))), "{run:?}");
            if name == CommandEvent::SessionEnd {
                continue;
            }
            let reply = json!({"hookSpecificOutput": {
                "hookEventName": name,
                "additionalContext": "Keep this.",
            }});
            assert_eq!(
                exits(&line, &reply.to_string())
                    .run(&request)
                    .await
                    .unwrap(),
                answer,
                "{name:?} {status}"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_shell_that_cannot_run_the_program_fails_at_each_observed_event() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    // A new file has no right to run.
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    for (name, event, _) in observed() {
        let request = request(event);
        for (program, status) in [(&missing, 127), (&file, 126)] {
            let line = format!("'{}'", program.display());
            let run = exits(&line, "").run(&request).await;
            assert!(
                matches!(run, Err(HandlerError::ExitCode { code, .. }) if code == status),
                "{name:?} {status}: {run:?}"
            );
        }
    }
}

/// A pre-tool failure can withhold the call, so its rules did not change.
#[cfg(unix)]
#[tokio::test]
async fn a_pre_tool_status_fails_by_the_policy_and_never_without_one() {
    let request = request(before());
    let deny = json!({"decision": "block", "reason": "Prepare a summary."}).to_string();
    for status in [1, 126, 127] {
        let line = format!("printf %s \"$STDOUT\"; exit {status}");
        for (policy, stdout, fails) in [
            (None, "", false),
            (None, "{}", false),
            (Some(FailurePolicy::Continue), "", true),
            (Some(FailurePolicy::Continue), "{}", false),
            (Some(FailurePolicy::Block), "", true),
            (Some(FailurePolicy::Block), "{}", true),
        ] {
            let mut hook = exits(&line, stdout);
            hook.policy = policy;
            let run = hook.run(&request).await;
            assert_eq!(
                matches!(
                    run,
                    Err(HandlerError::ExitCode { point: Point::BeforeTool, code })
                        if code == status
                ),
                fails,
                "{policy:?} {stdout:?}: {run:?}"
            );
            assert_eq!(run.is_ok(), !fails);
            // A refusal is a decision and never a failure.
            let mut hook = exits(&line, &deny);
            hook.policy = policy;
            assert!(matches!(
                hook.run(&request).await,
                Ok(Outcome::Block { .. })
            ));
            // An invalid reply fails the run whatever the policy is.
            let mut hook = exits(&line, "{Do not keep this.}");
            hook.policy = policy;
            assert!(matches!(
                hook.run(&request).await,
                Err(HandlerError::CommandReply(_))
            ));
        }
    }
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
        prop_assert!(outcome.validate(Point::BeforeTool).is_ok());
        let blocked = matches!(outcome, Outcome::Block { .. });
        prop_assert!(blocked);
    }
}

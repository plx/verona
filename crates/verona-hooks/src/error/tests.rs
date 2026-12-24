//! The recorded text of each failed run, and causes without private text (#790).

use std::time::Duration;

use serde_json::Value;
use verona_types::error::ErrorChain;

use super::*;

fn json_error(text: &str) -> JsonError {
    (&serde_json::from_str::<Value>(text).unwrap_err()).into()
}

/// The journal stores these texts, so an old and a new session must agree.
fn assert_recorded<const N: usize>(texts: [(HandlerError, &str); N]) {
    for (error, recorded) in texts {
        assert_eq!(error.to_string(), recorded);
    }
}

#[test]
fn a_decision_that_does_not_apply_keeps_its_recorded_text() {
    assert_recorded(
        [
            (
                OutcomeError::NoProposal,
                "only a proposed tool can be blocked or edited",
            ),
            (OutcomeError::NoStop, "continuation requires a stop event"),
            (
                OutcomeError::SessionEnding,
                "cannot add context while ending a session",
            ),
            (OutcomeError::BlankBlock, "empty hook block reason"),
            (OutcomeError::BlankContext, "empty hook context"),
            (OutcomeError::BlankContinuation, "empty continuation reason"),
        ]
        .map(|(error, text)| (error.into(), text)),
    );
}

#[test]
fn a_command_that_does_not_finish_keeps_its_recorded_text() {
    for (kind, noun) in [
        (HandlerKind::Command, "command hook"),
        (HandlerKind::VerifyUntilGreen, "verification"),
    ] {
        let lost = || io::Error::other("lost");
        let start = ProcessError::Spawn {
            program: "true".into(),
            source: lost(),
        };
        assert_recorded([
            (
                HandlerError::process(kind, start),
                &format!("could not run {noun}"),
            ),
            (
                HandlerError::process(kind, ProcessError::Wait(lost())),
                &format!("could not run {noun}"),
            ),
            (HandlerError::TimedOut(kind), &format!("{noun} timed out")),
            (HandlerError::Cancelled(kind), &format!("{noun} cancelled")),
            (
                HandlerError::NoExitCode(kind),
                &format!("{noun} terminated without an exit code"),
            ),
        ]);
    }
}

#[test]
fn an_unusable_command_keeps_its_recorded_text() {
    let encoding = serde_json::Error::io(io::Error::other("lost"));
    let text = String::from_utf8(vec![0xff]).unwrap_err().utf8_error();
    assert_recorded([
        (HandlerError::ScopeEvent, "no command event for this scope"),
        (HandlerError::NotAStop, "verification requires a stop event"),
        (
            HandlerError::NoDirectory,
            "missing command hook working directory",
        ),
        (
            HandlerError::Input(encoding),
            "cannot encode command hook input",
        ),
        (
            HandlerError::CombinedOutput,
            "command hook output streams were combined",
        ),
        (HandlerError::CheckNotRun(127), "could not run verification"),
        (HandlerError::NoOutput, "missing verification output"),
        (
            HandlerError::OutputTooLarge,
            "command hook output exceeded the byte limit",
        ),
        (
            HandlerError::Stdout(text),
            "command hook stdout is not UTF-8",
        ),
        (
            HandlerError::ExitCode {
                point: Point::BeforeTool,
                code: 127,
            },
            "pre-tool command hook exited unsuccessfully",
        ),
        (
            HandlerError::ExitCode {
                point: Point::Stop,
                code: 127,
            },
            "command hook exited unsuccessfully",
        ),
        (
            HandlerError::MissingScript,
            "command hook script seems to be missing",
        ),
        (
            HandlerError::CommandReply(json_error("{")),
            "invalid command hook JSON",
        ),
        (
            HandlerError::WrongEvent,
            "wrong event in command hook output",
        ),
        (
            HandlerError::ToolDecision,
            "tool decision outside a pre-tool command hook",
        ),
        (
            HandlerError::NoReason,
            "a stop decision needs a continuation reason",
        ),
        (
            HandlerError::Observed,
            "command hook cannot block an observed event",
        ),
    ]);
}

#[test]
fn a_failed_exchange_or_host_handler_keeps_its_recorded_text() {
    let quiet = || HttpError::FirstByteTimeout {
        after: Duration::ZERO,
    };
    assert_recorded([
        (
            HandlerError::TimedOut(HandlerKind::Http),
            "HTTP hook timed out",
        ),
        (HandlerError::Status(503), "HTTP hook returned status 503"),
        (HandlerError::Request(quiet()), "HTTP hook request failed"),
        (
            HandlerError::ReplyTooLarge,
            "HTTP hook reply exceeded the byte limit",
        ),
        (
            HandlerError::ReadReply(quiet()),
            "could not read HTTP hook reply",
        ),
        (
            HandlerError::HttpReply(json_error("{")),
            "invalid HTTP hook reply",
        ),
        (
            HandlerError::Host("the host's own text".into()),
            "the host's own text",
        ),
    ]);
}

#[test]
fn a_command_that_cannot_run_keeps_its_cause_without_the_program() {
    let error = HandlerError::process(
        HandlerKind::Command,
        ProcessError::Spawn {
            program: "private-program".into(),
            source: io::Error::new(io::ErrorKind::PermissionDenied, "permission denied"),
        },
    );
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        "could not run command hook: permission denied"
    );
    assert!(!format!("{error:?}").contains("private"), "{error:?}");

    let error = HandlerError::process(
        HandlerKind::VerifyUntilGreen,
        ProcessError::Wait(io::Error::other("no child")),
    );
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        "could not run verification: failed to wait for the command: no child"
    );
}

#[test]
fn a_json_error_has_the_fault_and_any_known_position_and_no_text() {
    for (text, expected) in [
        (
            "{\"a\":1,\n \"b\" private}",
            "invalid syntax at line 2 column 6",
        ),
        ("{\"private\":1,\n", "unexpected end at line 2 column 0"),
    ] {
        let error = json_error(text);
        assert_eq!(error.to_string(), expected);
        assert!(!format!("{error:?}").contains("private"));
    }
    // The parser loses the position inside a tagged enum.
    let error = serde_json::from_str::<crate::Outcome>(r#"{"outcome":"continue","private":1}"#)
        .unwrap_err();
    assert!(error.to_string().contains("private"), "{error}");
    let error = JsonError::from(&error);
    assert_eq!(error.position, None);
    assert_eq!(error.to_string(), "unexpected value");

    let error = serde_json::from_str::<u8>("\n\"private\"").unwrap_err();
    assert!(error.to_string().contains("private"), "{error}");
    let error = JsonError::from(&error);
    assert_eq!(error.to_string(), "unexpected value at line 2 column 9");
    assert_eq!(error.category, Category::Data);
}

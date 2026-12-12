# Lifecycle hooks

Rust hosts can register in-process handlers with `verona_hooks::Registry`.
Install the registry on an `AgentLoop` before submitting user input. Every
registration is explicit. The engine never discovers commands or contacts a
network service to install a handler.

```rust
use std::sync::Arc;
use async_trait::async_trait;
use verona_core::r#loop::AgentLoop;
use verona_hooks::{Event, Handler, Outcome, Point, Registry, Request};

struct RequireReport;

#[async_trait]
impl Handler for RequireReport {
    async fn run(&self, request: &Request) -> Result<Outcome, String> {
        if let Event::BeforeTool { call, .. } = &request.event
            && call.name == "publish_report"
            && call.arguments.get("summary").is_none()
        {
            return Ok(Outcome::Block {
                reason: "Include a summary before publishing the report.".into(),
            });
        }
        Ok(Outcome::Continue {})
    }
}

async fn install(agent: &mut AgentLoop) -> Result<(), Box<dyn std::error::Error>> {
    let mut hooks = Registry::default();
    hooks.register(Point::BeforeTool, "require-report", Arc::new(RequireReport))?;
    agent.install_hooks(hooks).await?;
    Ok(())
}
```

## HTTP handlers

Register a trusted endpoint explicitly. It receives the full event,
which can include user text, tool arguments and tool output.

```rust
use std::{sync::Arc, time::Duration};
use verona_hooks::{FailurePolicy, Point, Registry, http::HttpHook};

fn register(hooks: &mut Registry) -> Result<(), &'static str> {
    let hook = HttpHook::new(
        "https://hooks.example.org/check",
        Duration::from_secs(3),
        FailurePolicy::Block,
    )?;
    hooks.register(Point::BeforeTool, "review", Arc::new(hook))
}
```

The endpoint receives one JSON POST containing the native `Request`
saved for the hook operation. The request includes `handler`,
`session_id`, an optional journal `source` and `event`. For example,
a handler can inspect `event.point == "before_tool"`, `event.call.name`
and `event.call.arguments`, then reply with a successful HTTP status
and one JSON `Outcome`.

```json
{"outcome":"block","reason":"Please check the report first."}
```

To proceed, return `{"outcome":"continue"}`. A pre-tool handler can
replace the argument object with `{"outcome":"modify_input","input":{}}`.
Use `{"outcome":"add_context","text":"Report is ready."}` to send
context. The normal applicability rules below still apply.

Choose an HTTP or HTTPS URL with no embedded credentials or fragment.
The client connects directly, skips redirects and sends no retries.
One timeout covers the request and response, subject to the scheduler's
own time limit. A timed-out server may already have seen the request.
Non-success statuses, invalid decisions, replies over 64 KiB and timeouts
all fail the operation. Under `FailurePolicy::Block`, a failed pre-tool
hook stops dispatch. Under `FailurePolicy::Continue`, later handlers and
the usual permission checks still run. Both policies preserve explicit
refusals and interruptions. Replay never resends a request.

## Delivery

| Point | Delivery |
| --- | --- |
| `SessionStart` | Installation on the first epoch of a new session |
| `UserMessage` | A newly received user message before the next preparation |
| `BeforeTool` | Each model proposal, in model order, after deferred dispatch resolution and before authorization |
| `AfterTool` | A recorded tool outcome, including a refusal or failure, before the next preparation or stop |
| `ScopeEnter` and `ScopeClose` | Each attempt opened or closed in a committed transition |
| `Stop` | The end of a turn, including an interruption or iteration limit |
| `SessionEnd` | An explicit `agent.end_session().await?` before the journal is sealed |

A turn can stop and another can begin in the same session. A host that
disconnects temporarily can return the session with `agent.into_session()`.
Reattaching to an existing epoch observes only new activity. Replay and
disconnect never invoke end handlers. End the session only when the work
is complete and operations are settled. Sealing is permanent.

If the host drops an in-flight `end_session` future, call it again. An
interrupted cleanup returns `LoopError::InterruptedEndHandler` with the
operation ID and handler name. Its effects remain unknown, even after a
restart. Verify the external outcome, then call
`agent.reconcile_end_handler(operation_id, outcome)?` with
`OperationState::Completed`, `Failed` or `Cancelled`. Retry `end_session`
to run remaining handlers and seal. Reinstall the same named registrations
if reopening. Verona never repeats a settled cleanup.

## Handler decisions

Handlers run in registration order. A pre-tool handler may replace the
argument object with `ModifyInput`. Later handlers see the replacement.
Verona evaluates the final arguments under its normal permission rules.
A `Block` ends that chain, records a failed tool result with the supplied
reason and leaves the tool unexecuted. No outcome grants permission.

`AddContext` queues external text for the next legal input boundary.
The model sees an external hook label. The frozen input cites the handler
operation so observation-dependent rules also apply after replay.
This text never triggers a user-message hook. Context added at a turn
stop waits for another turn. Adding context during session termination
is rejected. `ModifyInputAndAddContext` combines an edit and a message
in one pre-tool response. `Continue` advances to the next registration.

Each handler gets a separate operation with its own immutable request and
outcome. The engine records the request and start before polling the
handler. The scheduler timeout bounds each asynchronous handler, which
must release its work when cancelled. An invalid response, error, panic
or timeout records a failed operation. By default a pre-tool failure prevents
dispatch. Failures at observational points do not undo an event or veto
termination. Journal errors propagate to the caller.

During a run, the engine accepts input and control changes while a handler
waits. Interrupting an active observation cancels the handler operation and
preserves the observed message, tool outcome or scope transition.

## Command hooks

Use a trusted command in a host registration. For example, a host can
reuse a [Claude Code hook](https://code.claude.com/docs/en/hooks) that
reads a proposed tool call from stdin.

```rust
use std::{sync::Arc, time::Duration};
use verona_exec::process::CommandSpec;
use verona_hooks::{Point, Registry, command::CommandHook};

fn report_hooks() -> Result<Registry, &'static str> {
    let mut hooks = Registry::default();
    let command = CommandSpec::program("python3", ["/opt/hooks/report.py"])
        .cwd("/work/project")
        .timeout(Duration::from_secs(5));
    hooks.register(Point::BeforeTool, "report", Arc::new(CommandHook::new(command)?))?;
    Ok(hooks)
}
```

Each process receives one newline-terminated JSON object. Every object
includes `hook_event_name`, `session_id` and the absolute command `cwd`.
Pass any required environment entries explicitly with `.env()`. Verona
starts with a clean environment. Choose a command timeout shorter than
the scheduler timeout to leave time for process cleanup.

| Claude Code name | Subscription | Other input fields |
| --- | --- | --- |
| `SessionStart` | `SessionStart` | `source` is `startup` |
| `SessionEnd` | `SessionEnd` | `reason` is `other` |
| `UserPromptSubmit` | `UserMessage` | `prompt` joins the text blocks with newlines |
| `PreToolUse` | `BeforeTool` | `tool_use_id`, `tool_name`, `tool_input` |
| `PostToolUse` | `AfterTool` on success | Same tool fields plus `tool_response` as structured output or text |
| `PostToolUseFailure` | `AfterTool` otherwise | Same tool fields plus `error` and `is_interrupt` |
| `Stop` | `Stop` | `stop_hook_active` is `false` |

The two post-tool events share a registration. Check the event name in
the script. Tool names and arguments use Verona's schemas. Scripts that
rely on Claude-specific tool names, `transcript_path` or `permission_mode`
need adaptation. Scope transitions have no command mapping.

For example, a pre-tool hook can print this JSON to refuse a call.

```json
{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"Prepare a summary first."}}
```

The matching `hookSpecificOutput` can also supply `updatedInput` (the
complete replacement object) and `additionalContext` (external text).
An `allow` decision continues normal permission checks. Verona has no
command-driven approval dialog or deferred tool resumption, so `ask`
and `defer` withhold the call. A top-level `continue: false` or legacy
`decision: "block"` also refuses a proposal. Committed events cannot be
undone. A refusal after a tool contributes feedback, while refusals at
other observational points record a failed hook.

Exit 2 always refuses a proposed tool, even with an `allow` reply.
The model sees the JSON refusal reason when present, otherwise stderr
or a generic explanation. Other exit codes apply JSON decisions. Plain
text on exit 0 supplies context for `SessionStart` and `UserPromptSubmit`.
Other plain output leaves the event unchanged.

Verona treats stdout enclosed in braces as a JSON reply. Invalid JSON,
wrong event names, process errors and timeouts fail the handler and
withhold a proposed call. Each stream is limited to 64 KiB. Truncation
fails the handler before any partial output can take effect.

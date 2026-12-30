# Lifecycle hooks

Rust hosts can register in-process handlers with `verona_hooks::Registry`.
A host that drives the `Engine` passes the registry to
`EngineBuilder::with_hooks`, as the CLI does. A host that drives one
`AgentLoop` installs it with `AgentLoop::install_hooks` before submitting
user input. The CLI builds this registry from
[authorized settings](../../docs/configuration.md#lifecycle-hooks).
Library hosts opt in explicitly.

Each `verona_hooks::HandlerName` must contain at least one non-whitespace
character and be unique at its hook point. The journal, the log and the
model can show a name, so never put a secret in one. `Registry::register`
accepts a string and checks both rules. `Request.handler` holds the
validated name. In JSON the name is the original string, including any
spaces and colons.
The journal records the external actor as `hook:<name>`.

```rust
use std::sync::Arc;
use async_trait::async_trait;
use verona_core::{api::EngineBuilder, r#loop::AgentLoop};
use verona_hooks::{
    Event, Handler, HandlerError, Outcome, Point, RegisterError, Registry, Request,
};

struct RequireReport;

#[async_trait]
impl Handler for RequireReport {
    async fn run(&self, request: &Request) -> Result<Outcome, HandlerError> {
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

fn hooks() -> Result<Registry, RegisterError> {
    let mut hooks = Registry::default();
    hooks.register(Point::BeforeTool, "require-report", Arc::new(RequireReport))?;
    Ok(hooks)
}

// An `Engine` host hands the registry to the builder, as the CLI does.
fn with_hooks(builder: EngineBuilder) -> Result<EngineBuilder, RegisterError> {
    Ok(builder.with_hooks(hooks()?))
}

// A host that drives one `AgentLoop` installs the registry on it.
async fn install(agent: &mut AgentLoop) -> Result<(), Box<dyn std::error::Error>> {
    agent.install_hooks(hooks()?).await?;
    Ok(())
}
```

A run that fails returns a `HandlerError`. Return a failure of your own as
`HandlerError::Host`, with any error type inside. The journal records the
error's message, with known secrets redacted, and leaves out its causes, so
put what a reader needs in the message. The log gets a
[warning](../../docs/configuration.md#when-a-hook-fails) with the handler's
name, its point and the kind of failure. For your own error it says only
`handler returned an error`, because the message could hold a secret. A
handler that this crate provides fails with one of the other variants, and
`CommandHook::new`, `HttpHook::new` and `VerifyUntilGreen::new` return a
`SetupError`.

## HTTP handlers

Register a trusted endpoint explicitly. It receives the full event,
which can include user text, tool arguments and tool output.

```rust
use std::{error::Error, sync::Arc, time::Duration};
use verona_hooks::{FailurePolicy, Point, Registry, http::HttpHook};

fn register(hooks: &mut Registry) -> Result<(), Box<dyn Error>> {
    let hook = HttpHook::new(
        "https://hooks.example.org/check",
        Duration::from_secs(3),
        FailurePolicy::Block,
    )?;
    hooks.register(Point::BeforeTool, "review", Arc::new(hook))?;
    Ok(())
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
| `BeforeTool` | Model proposals in order after deferred dispatch resolution and before authorization. Native package calls must first pass their original input contract. |
| `AfterTool` | A recorded tool outcome, including a refusal or failure, before the next preparation or stop |
| `ScopeEnter` and `ScopeClose` | Each attempt opened or closed in a committed transition |
| `Stop` | Each candidate turn ending or a terminal interruption, budget, iteration or provider stop |
| `SessionEnd` | An explicit `agent.end_session().await?` before the journal is sealed, in a library host only |

Only a library host that owns an `AgentLoop` delivers `SessionEnd`, by
calling `end_session`. The `verona` CLI never calls it. Sessions under
`verona run`, `verona serve` and `verona serve --acp` stay resumable, so
their `SessionEnd` handlers, including imported Claude Code hooks, do not
run until the engine can end a session
([#399](https://github.com/plx/verona/issues/399)). `verona config validate`
and `verona doctor` name such handlers in a warning.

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

When checking earlier deliveries, `end_session` ignores an otherwise
valid request with a blank handler name. No registration can match it.
Malformed requests, including repeated fields such as `session_id`, stop
the check before cleanup runs or the session is sealed.

## Stop checks and bounded continuation

At a natural end of turn a stop handler can return
`Outcome::RequireContinuation { reason }`. The first effective request
ends that handler chain and supplies the reason to the next model call as
external context. An ordinary `Continue` advances to the next handler.
An `AddContext` alone waits for a future run.

A stop sequence is a natural end of turn too. The handler sees
`Stop::EndTurn` for it, so stop checks and `VerifyUntilGreen` run and can
require a continuation. `Stop::Provider` is reserved for a provider stop
that cuts the turn short, such as the output limit or a refusal.

To check work until a local command succeeds, install a trusted verifier
before the first input. For example, this host permits at most two extra
turns during a run.

```rust
use std::{error::Error, sync::Arc, time::Duration};
use verona_exec::process::CommandSpec;
use verona_hooks::{Point, Registry, VerifyUntilGreen};

fn checks() -> Result<Registry, Box<dyn Error>> {
    let command = CommandSpec::program("/opt/project/check", ["--quick"])
        .cwd("/work/project")
        .timeout(Duration::from_secs(10));
    let mut hooks = Registry::default().with_max_continuations(2);
    hooks.register(Point::Stop, "check", Arc::new(VerifyUntilGreen::new(command)?))?;
    Ok(hooks)
}
```

The command gets empty stdin and only explicitly configured environment
entries. Exit 0 accepts the candidate. A nonzero exit requests another
turn with the status and up to 4 KiB of combined diagnostics. Launch
errors, signals, timeouts and the exit statuses 126 and 127 fail the
operation without forcing a turn. Verification skips other stop reasons.

A shell exits with 127 when it cannot find a command and with 126 when it
cannot run one. So a command with a wrong path costs no extra turn, and the
log gets a [warning](../../docs/configuration.md#when-a-hook-fails). This also
applies when the check itself starts and then ends with one of these statuses,
for example because a tool that it calls is not installed. To report a failed
check, exit with another status.

Verona does not look for a missing script in the output of this verifier,
because a real check can print `No such file` for good reasons. An
interpreter such as `python3` exits with 2 when its script does not exist, and
that requests another turn. To avoid this, make the script executable, start
it with a `#!` line and set its own path as the command.

The default allowance is one extra turn per run, shared by all stop
handlers. Zero allows observations only. The model invocation guard and
ordinary budgets still apply. Interruptions and terminal provider stops
cannot be overridden. A new user message received during a check remains
ordinary input.

Each stop request records `continuations` used and `remaining` allowance.
An effective continuation commits the handler outcome and message together.
The next frozen invocation cites the hook operation. A check can still
report failure on the last candidate, but no extra input is queued when
the allowance is exhausted. The model's turn then ends normally. Inspect
the recorded result before treating the check as successful.

## Handler decisions

Handlers run in registration order. A pre-tool handler may replace the
argument object with `ModifyInput`. Later handlers see the replacement.
When Verona checked the model's arguments against the tool's input schema,
it checks the final arguments again without repairing them. If they no
longer match, it refuses the call and names the last handler that changed
them. Verona evaluates the final arguments under its normal permission
rules.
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

## Settings files

`verona_hooks::config::load` reads the current executable configuration.
Call it with the same `ConfigRoot` used to decide workspace trust. The
loader never starts a handler. `Registry::matching` lists subscriptions,
while `Registry::for_event` selects handlers for delivery. A skipped
matcher produces no operation. Verona attaches subscriptions before it
accepts input and runs startup hooks before observing the first message.

The CLI can reuse a foreground [Claude command hook](https://code.claude.com/docs/en/hooks).
For example, this settings file subscribes to two tools.

```json
{
  "hooks": {
    "PreToolUse": [{
      "matcher": "write|edit",
      "hooks": [{
        "type": "command",
        "command": "/opt/hooks/review-input",
        "args": [],
        "timeout": 5
      }]
    }]
  }
}
```

Verona imports only command entries on overlapping events. It runs the
selected handlers serially, in registration order. Tool names refer to
Verona tools. `SessionStart` matches `startup` and `SessionEnd` matches
`other`. `Stop` and `UserPromptSubmit` ignore matchers. Omitted matchers,
an empty string or `*` match all values. Simple names separated by commas
or pipes match exactly. Other patterns use unanchored Rust regular
expressions. Patterns outside that syntax fail validation.

An error in a Claude settings file names the file and its layer (user, project
or local) and gives the line and column of invalid JSON, or the event and
the indices of the group and the hook, counted from 0. For example,
``invalid hook at `hooks.PreToolUse[0].hooks[1]`: unsupported command shell``.
It never quotes the file. An error in the `[hooks]` section names the key and
where it is set. It also names the handler, if the settings read well but the
handler cannot be registered.

Each settings file is limited to 1 MiB. Invalid settings and unsupported
command conditions such as `if`, background execution and PowerShell
commands fail validation. Verona uses a clean command environment. For
Claude imports it sets `CLAUDE_PROJECT_DIR` to the starting directory and
expands `${CLAUDE_PROJECT_DIR}` in direct program and argument strings.
Shell commands read the environment variable in the ordinary way. Claude
timeouts use seconds and default to 30 for `UserPromptSubmit`, 1.5 per
`SessionEnd` handler and 600 otherwise, subject to the engine deadline.

For imported `PreToolUse` commands, `onFailure` defaults to `"continue"`.
Set it to `"block"` to withhold the proposal on command errors, timeouts
or an unsuccessful exit, including a nonzero exit with an allow reply.
Native `before_tool` settings use `failure_policy` and default to
`"block"`. Exit 2 still refuses the tool under either policy. Verona
rejects `onFailure: "block"` outside `PreToolUse`. Failure cannot veto
an already recorded observation.

## Command hooks

Use a trusted command in a host registration. For example, a host can
reuse a [Claude Code hook](https://code.claude.com/docs/en/hooks) that
reads a proposed tool call from stdin.

```rust
use std::{error::Error, sync::Arc, time::Duration};
use verona_exec::process::CommandSpec;
use verona_hooks::{Point, Registry, command::CommandHook};

fn report_hooks() -> Result<Registry, Box<dyn Error>> {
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
| `Stop` | `Stop` | `stop_hook_active` is true after a forced continuation in this run |

The two post-tool events share a native point. Claude settings filter
them by event name. A native registration sees both. Tool names and
arguments use Verona's schemas. Scripts that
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
undone. A refusal after a tool contributes feedback. For `Stop`, a
`decision: "block"` with a reason, exit 2 with stderr, or
`hookSpecificOutput.additionalContext` requests bounded continuation.
An explicit `continue: false` ends this check without requesting a turn.
Refusals at other observational points record a failed hook.

Exit 2 always refuses a proposed tool, even with an `allow` reply.
The model sees the JSON refusal reason when present, otherwise stderr
or a generic explanation. Plain text on exit 0 supplies context for
`SessionStart` and `UserPromptSubmit`. Other plain output on exit 0 leaves
the event unchanged.

With any other exit code, a JSON reply still decides. Without one the run
fails: it adds no context and gives no decision of its own. A shell exits
with 127 when it cannot find a program and 126 when it cannot run it. Verona
follows the [exit code table](https://code.claude.com/docs/en/hooks#exit-code-output)
of Claude Code, as read on 23 December 2026:

| Stdout, with an exit code other than 0 and 2 | Claude Code | Verona |
| --- | --- | --- |
| A valid JSON reply | Success. The fields alone decide. With `onFailure: "block"` it is a failure | The same. For `before_tool`, `failure_policy = "block"` has that effect too |
| JSON that is not valid | Non-blocking error, with a notice | The run fails, with a warning in the log |
| Plain text or nothing | Non-blocking error, with a notice | The run fails, with a warning in the log |

Two cases at `before_tool` differ. A command from Verona's own settings blocks
the call when it fails, unless its `failure_policy` is `"continue"`. And a
`CommandHook` that a library host registers has no policy for exit codes: with
plain text or no output the run completes and the call goes on. A reply that is
not valid JSON still fails that run, which blocks the call.

Exit 2 has one exception, at `Stop`. An interpreter such as `python3` can also
exit with 2 because the script does not exist, and each extra turn is a paid
request. So the run fails, with a warning in the log and no extra turn, when a
`Stop` command:

- exits with 2,
- prints nothing but whitespace to stdout, and
- writes `No such file` or `can't open` to stderr, in any letter case.

A script that refuses on purpose with one of these texts in its own reason
fails in the same way. To ask for another turn with such a reason, print
`{"decision":"block","reason":"..."}` on stdout. With any other text on stdout,
except a reply with `continue: false`, exit 2 asks for another turn as before.

Claude Code has the same exception, as read on 24 December 2026. Its page names
more events. Verona's other events have no exception:

| Event | Exit 2 when the script is missing |
| --- | --- |
| `Stop` | The run fails and the turn ends. A subagent runs in a child session, whose end is a `Stop` too |
| `SubagentStop`, `TaskCompleted`, `TeammateIdle` | Verona does not import hooks for these events |
| `PreToolUse` | The tool call is refused |
| `PostToolUse`, `PostToolUseFailure` | The model reads stderr with its next input. This asks for no extra turn |
| `SessionStart`, `UserPromptSubmit`, `SessionEnd` | The run fails, as it does for any exit 2 |

Verona treats stdout enclosed in braces as a JSON reply. Invalid JSON,
wrong event names, process errors and timeouts fail the handler. The
failure policy then applies. Each stream is limited to 64 KiB. Truncation
fails the handler before any partial output can take effect.

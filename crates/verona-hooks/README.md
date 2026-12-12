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
is rejected. `Continue` simply advances to the next registration.

Each handler gets a separate operation with its own immutable request and
outcome. The engine records the request and start before polling the
handler. The scheduler timeout bounds each asynchronous handler, which
must release its work when cancelled. An invalid response, error, panic
or timeout records a failed operation. A pre-tool failure prevents
dispatch. Failures at observational points do not undo an event or veto
termination. Journal errors propagate to the caller.

During a run, the engine accepts input and control changes while a handler
waits. Interrupting an active observation cancels the handler operation and
preserves the observed message, tool outcome or scope transition.

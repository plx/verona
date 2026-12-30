# Glossary: verona-core

Shared terms and the Types table are in the
[root glossary](../../GLOSSARY.md); this file adds this crate's words.

## Terms

- A **packaged tool** uses `PackagedTool` in
  `crates/verona-core/src/scheduler/packaged.rs` to bind a frozen
  executable to a probed sandbox. Each authorized invocation gets one
  supervised exchange with the final arguments.
- **Engine**: `Engine` (`crates/verona-core/src/api/engine.rs`) serves one
  project's sessions. `Engine::open` starts or resumes a session, runs
  reconciliation, and returns the original session for a repeated start,
  even after a restart. `Engine::suspend` interrupts every run.
- **Writer, handle and reader**: the writer is the one `Session`
  (`crates/verona-core/src/session.rs`) that commits to a session's
  journal, under the store's [writer lease](../verona-store/GLOSSARY.md).
  `Session::commit` applies `EventDraft`s through the reducer and appends
  them at the expected head, or fails with `SessionError::HeadMoved` and
  changes nothing; the loop never retries. The writer is dropped when the
  last `SessionHandle` and its run are gone. Pending approvals live only in
  the writer and do not survive its restart (#401). A `SessionReader`
  (`crates/verona-core/src/api.rs`) reads and follows without keeping the
  writer alive. Telemetry's `Writer` is something else.
- **Session environment**: `SessionEnv`
  (`crates/verona-core/src/session.rs`), the journal, object store, id
  source and `Clock` of one session; a third meaning of
  [environment](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **Frontier**: as in the
  [root glossary](../../GLOSSARY.md#session-data-model). Here the
  `through` of `SessionReader::state_at` is one; the reader answers from
  that prefix of the journal even after the writer has moved on.
- **Run and loop stop**: `AgentLoop::run` (`crates/verona-core/src/loop.rs`)
  invokes the model and runs tool calls until it stops with a `LoopStop`:
  `EndTurn`, `Interrupted`, `Stopped(StopReason)`, `IterationLimit` or
  `BudgetLimit`. API docs call one run a turn (`SessionHandle::wait_idle`).
  `StopReason::ends_turn` (`crates/verona-provider/src/event.rs`) treats
  `EndTurn` and `StopSequence` as natural turn endings. Stop hooks see
  `end_turn` for both.
- **Iteration and budget**: an iteration is one model invocation.
  `LoopConfig::max_iterations` caps one run. `Quota`
  (`crates/verona-core/src/budgets.rs`), set in `[budgets]`, caps a
  session, each child, or a scope across its retries: billed tokens (input
  with cache reads and writes, plus output), catalog-estimated cost in
  millionths of a US dollar (`MicroUsd`), milliseconds since creation, and
  iterations, which count fallbacks but not HTTP retries.
- **Freeze**: store a value as an immutable object and journal its
  `ObjectRef` before using it, so replay reads it and never recomputes it:
  a prepared request (`PreparedInvocation`), its `FrozenModelConfig`
  (`crates/verona-core/src/prepare.rs`), a check's command.
- **Frozen packages**. `FrozenPackages`
  (`crates/verona-core/src/prepare/packages/snapshot.rs`) binds an epoch
  to package bytes, resolved dependencies, implementations and host aliases.
  Each package revision covers its inputs and external dependency revisions.
  The generating invocation identifies the preamble that holds the index.
- **Request kind**: `RequestKind` (`crates/verona-core/src/prepare.rs`), what
  a recorded request was made for: the conversation, the summary of a fetched
  page or the handoff of a compaction. Its first source tells, not its role.
- **Transport attempt and fallback**: one send of a frozen request's exact
  bytes under the provider's `RetryPolicy` is a `TransportAttempt`, numbered
  from 1 (`crates/verona-core/src/retry.rs`); retries keep the invocation. A
  provider fallback freezes a new input for a new invocation. Neither is a
  scope [attempt](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **Batch and barrier**: the scheduler
  (`crates/verona-core/src/scheduler.rs`) runs adjacent calls to
  `ConcurrencyClass::Read` tools together as a batch; any other call is a
  barrier and runs alone. Results are committed in the model's call order.
- **Steering**: `Steering` (`crates/verona-core/src/interrupt.rs`), the
  input handle for one run. The writer commits each message, interrupt or
  control change before acknowledging it; a message reaches the context
  only between complete protocol groups.
- **Scope tools**: `scope_enter`, `scope_finish`, `scope_succeed`,
  `scope_retry`, `scope_rewind`, `scope_fold`, `scope_raise`, `scope_note`
  and `scope_export` (`scope_tools::Command`,
  `crates/verona-core/src/scope_tools.rs`), registered as built-in tools by
  `LoopSetup::with_scope_tools`. A call is a scope tool call when the
  registered tool is one of these instances, not by name alone.
- **After-edit check**: the `[checks] after_edit` command
  (`crates/verona-core/src/checks.rs`), run after a tool round that changed a
  file; a failure opens a repair scope whose contract freezes the command.
  `changed_file` checks declared file access and the reported mutations,
  including the successful edits of a partially failed patch.
- **Reconciliation**: `recovery::reconcile`
  (`crates/verona-core/src/recovery.rs`). In one commit, calling no model or
  tool, it fails invocations never dispatched, marks dispatched ones and
  running operations outcome-unknown, cancels operations never started, and
  completes an unfinished tool round.
- **Child session**: a session another session starts (`ChildSession`,
  `crates/verona-core/src/api/engine/children.rs`), with its own journal and
  writer, run as `ChildRole.role` (default `child`) within `ChildLimits`.
  `EngineBuilder::preambles` builds its preamble for the model that it starts
  on, as for every new session, and for the tools on its list. The recorded
  list names `tool_search` and `call_tool` unless the profile denies them, and
  the child gets them if a tool on the list is deferred. Messages between the
  two sessions are journaled on both sides under one `MessageId`.
- **Transcript**: `SessionReader::transcript`
  (`crates/verona-core/src/api/transcript.rs`), the client's durable events
  rebuilt from journal events and immutable objects alone, through the
  protocol's [wire mirrors](../verona-protocol/GLOSSARY.md).

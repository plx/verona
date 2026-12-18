# Review notes: verona-core

Apply the [root checklist](../../REVIEW.md) first. These items cover the
engine: the session writer, the loop and scheduler, the public API and the
conversions to the client protocol.

- Every journal change goes through `Session::commit` (`src/session.rs`):
  the reducer checks the drafts on a copy of the state, and the append
  names the head it expects. `SessionError::HeadMoved` is returned, never
  retried by the loop. What the writer acts on can be rebuilt from the
  journal by `Session::open`. Today pending approvals live only in the
  writer and are lost on restart (#401).
  ([spec 3.5](../../docs/spec/data-model.md#35-reconstruction-is-pure),
  [spec 14.1](../../docs/spec/data-model.md#141-initial-execution-constraint))
- A client command takes effect once. Its events are committed inside
  `Session::with_command`, which stamps `client_command_id` on each, and
  `Receipts` (`src/api/engine.rs`) finds earlier commands only through that
  field. `Engine::open` finds an earlier start by reading each session's
  creation event under `session-start.lock`. A retried id returns the first
  receipt, also after a restart. Today a panic in the driver that
  `SessionHandle::submit_once` spawns leaves the submitter and every retry
  waiting forever (#794).
  ([spec 3.2](../../docs/spec/data-model.md#32-event-envelope),
  [spec 8.1](../../docs/spec/data-model.md#81-a-small-internal-primitive))
- Nothing is sent before it is frozen and journaled. `prepare` stores the
  request bytes, source map, model config and transformations as objects and
  commits `invocation.prepared`, dispatch intent is committed before the
  request goes out, and a retry resends the frozen bytes (`src/retry.rs`).
  After a crash, `recovery::reconcile` records what may have happened in one
  commit and calls no model or tool. A frozen object is read through
  `controls::read_object`, which keeps missing, corrupt and undecodable apart.
  Today `edit_denial` (`src/scheduler/patch.rs`) reads with `.ok()` and tells
  the model the tool "was not offered" (#791).
  ([spec 13.1](../../docs/spec/data-model.md))
- The scheduler journals each call's permission decision before the tool
  runs, gives only allowed calls `operation.started`, and commits results
  in the model's call order, even when a batch of reads finishes out of
  order (`src/scheduler.rs`). A new kind of external effect is authorized
  and journaled the same way before it starts.
  ([spec 14.3](../../docs/spec/data-model.md))
- Every `ToolResult` passes through `redact::result`
  (`src/scheduler/redact.rs`) before the journal or the spill store sees
  it, as the calls in `src/scheduler.rs` and `src/scheduler/scripts.rs`
  do. A new path that stores tool output, and a new text field on
  `ToolResult`, is scrubbed too. The `SecretList` is the host's
  (`SchedulerConfig::secrets`), the same one the log sinks use.
  ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- A wire mirror is converted in one function that names every variant it
  converts from, so a new variant fails to compile rather than at run time:
  `src/stream.rs`, `src/api/transcript.rs`, `src/api/approvals.rs` and the
  permission mode in `src/scheduler.rs`. Today `api/transcript.rs` converts
  `Rendering`, `Disposition` and reasoning effort through a serde JSON round
  trip. #758 replaces the `Rendering` one and #777 the effort one; no issue
  changes `Disposition`. A `ToolContent` variant that a match does not name is
  dropped by `result_blocks` (`src/loop.rs`) and refused by `output`
  (`src/api/transcript.rs`) (#758).
  ([AGENTS.md](../../AGENTS.md#types-and-shared-definitions))
- Store calls, file locks and replays run on a blocking thread, never inline on
  a runtime worker, and a `std::sync::Mutex` guard covers in-memory state only,
  never a store call, a file lock or an `.await`. Today the session writer
  appends inline (`Session::commit_recorded`), `Engine`'s `sessions` map stays
  locked across `Engine::open`'s start lock, session scan and replay, and
  `Active.writer` across journal commits (`src/api/engine.rs`) (#793).
- Adapter behavior is chosen from what the adapter declares, such as
  `ProviderAdapter::dialect`, not by comparing its id with a string. Replay,
  compaction and scope cost take a recorded invocation's dialect from
  `recorded_dialect` (`src/scope_tools/materialize.rs`), which reads the
  recorded `wire_dialect` and falls back to the adapter id only for an input
  recorded without one.
  ([spec 13.1](../../docs/spec/data-model.md))
- A tool is recognized by its registered instance or its metadata, as
  `scope_tools::command` does (the advertised name, then `Arc::ptr_eq` against
  `TOOLS`), never by its name alone. Today `tool_info` (`src/scheduler.rs`),
  `changed_file` (`src/checks.rs`), `src/scheduler/file_changes.rs` and
  `src/scheduler/patch.rs` match name literals (#766, #765).
- Whether a run completed is decided in one place, and a new consumer of
  `LoopStop` uses it. Today only `StopReason::EndTurn` gives
  `LoopStop::EndTurn` (`src/loop.rs`). Child outcomes, compaction, web
  summaries, the CLI and the ACP host each treat a stop sequence as completed,
  and stop hooks do not (#754).
- `tests/workspace_layout.rs` enforces the dependency rules for the whole
  workspace. A PR that edits it changes a rule, so it updates
  [AGENTS.md](../../AGENTS.md#dependency-direction) in the same PR and says
  why, and an entry it adds to `PURE_ALLOWED` or `TYPES_ALLOWED` does no
  I/O.

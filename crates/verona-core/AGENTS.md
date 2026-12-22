# Agent notes: verona-core

The [root AGENTS.md](../../AGENTS.md) applies first.

## Ownership

- Own `Engine` in `crates/verona-core/src/api/engine.rs`, the session
  writer, loop, scheduler, scope tools, recovery and wire conversions.
- Update root `AGENTS.md` with any rule change in
  `crates/verona-core/tests/workspace_layout.rs` or
  `crates/verona-core/tests/conventions/`.
- Does not own the qualified tool name grammar (`ToolOrigin`,
  `crates/verona-tools/src/registry.rs`): never spell `mcp__` by hand.
  Today `crates/verona-core/src/prepare.rs` does (#767).

## Rules

- Commit journal changes only through `Session::commit`. Return
  `SessionError::HeadMoved`; never retry it. Journal a frozen request
  before sending it.
- Choose a request's edit tools and search only in `select_tools`.
- Keep store calls, file locks, replays and process work off runtime
  workers and outside `std::sync::Mutex` guards. Today
  `SessionHandle::resume` holds the writer lock across a commit
  (`crates/verona-core/src/api/engine.rs`, #793).
- Take the times and ids the journal records from `SessionEnv`. Today
  `SessionHandle::notify` and `send_interruptible_prompt` mint client
  command ids from `SystemIdGen`, and no issue changes that.
- Choose adapter behavior from what the adapter declares, such as
  `ProviderAdapter::dialect`, never from its id. Take a recorded
  invocation's dialect from `recorded_dialect`.
- Recognize a tool by its registered instance or metadata, never by name
  alone. Today `tool_info`, `changed_file`, `edit_denial` and
  `AgentLoop::observe_local_file` match name literals (#765, #766).
- Pass every `ToolResult` through `redact::result` before the journal or
  the spill store sees it.
- Convert a wire mirror in one function whose match names every variant.
- Decide whether a run completed in one place: `StopReason::ends_turn`.
- Log edit, capture and symbol-query failure kinds. Keep paths private and
  omit causes.
- Carry `verona_log::Span::current()` across task and worker hops.
- Keep a failure's cause. Today `edit_denial` reports a failed object read
  as "was not offered" (#791).

## Types

- Record and recognize `verona_hooks::HandlerName` with `hook_actor` and
  `actor_handler` in `crates/verona-core/src/hooks.rs`. Other external
  actors keep arbitrary names.
- `Clock`, `SystemClock` and `ManualClock` come from `verona_types::time`.
  An engine session's `SessionEnv` shares its `ProjectStore`'s clock and
  ids (`SessionEnv::for_project`).
- The client's command id is `verona-protocol`'s `CommandId`, imported as
  `ClientCommandId`, and `Approvals` keys approvals by `String`. #780 types
  both.
- Use `BilledTokens` and `Millis` in `Quota`.

## Tests

- `crates/verona-core/tests/`. The `e2e` test and
  `tests/engine_api/decision_evaluation.rs` compile sources from
  `crates/verona-testkit/tests/`; `wire_stdio` runs an engine as a child
  process.
- `cargo test -p verona-core`
- `cargo clippy -p verona-core --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

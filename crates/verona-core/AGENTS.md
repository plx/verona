# Agent notes: verona-core

The [root AGENTS.md](../../AGENTS.md) applies first.

## Ownership

- Own `Engine` in `crates/verona-core/src/api/engine.rs`, the session
  writer, loop, scheduler, scope tools, recovery and wire conversions.
- Update root `AGENTS.md` with any rule change in
  `crates/verona-core/tests/workspace_layout.rs` or
  `crates/verona-core/tests/conventions/`.
- Use the qualified tool name grammar in `verona_types::tool_name`.
  Check `ToolOrigin` in the registry for the actual origin.

## Rules

- Journal only via `Session::commit`. Return `SessionError::HeadMoved`
  without retry. Journal a frozen request before sending it.
- Take a command's `Place` (`crates/verona-core/src/api/engine/order.rs`)
  before any await. Let answers and interrupts pass waiting commands.
- Choose a request's edit tools and search only in `select_tools`.
- Keep store calls, file locks, replay and processes off workers and outside
  `std::sync::Mutex` guards. Use `SessionReader::offload` in async code.
- Check project definitions with `SchedulerConfig::discovery_gate`, also in
  `PackagePlan` (`crates/verona-core/src/prepare/packages.rs`).
- Bind schemas with `PreparedPackages::bind_schema` and freeze native
  tool inputs with `RequestPreamble::with_native_input`.
- Take journal times and ids from `SessionEnv`. Today
  `engine_command_id` (`crates/verona-core/src/api/engine.rs`) mints client
  command ids from `SystemIdGen` (no issue yet).
- Use `ProviderAdapter::dialect` for live requests and `recorded_dialect`
  for past ones. Never infer behavior from adapter ids.
- Bind views and commands with `CheckedTemplate`.
- Recognize a tool by its registered instance or metadata, never by name
  alone. Get file access from `RegisteredTool::builtin_files`.
- Pass every `ToolResult` through `redact::result` before the journal or
  the spill store sees it.
- Decide whether a run completed in one place: `StopReason::ends_turn`.
- Log edit, capture, compare, hook, login and symbol-query failure kinds,
  without paths or causes.
- Carry `verona_log::Span::current()` across task and worker hops.
- Propagate `controls::read_object` and `read_stored_object` errors.
  Use `FrozenPackages::for_invocation` for the generating request.

## Types

- Use `hook_actor` and `actor_handler` (`crates/verona-core/src/hooks.rs`)
  for `verona_hooks::HandlerName`. Other external actors keep arbitrary names.
- `Clock`, `SystemClock` and `ManualClock` come from `verona_types::time`.
  Share the `ProjectStore` clock and ids via `SessionEnv::for_project`.
- Use `verona_protocol::command::ClientCommandId` and give each approval its own
  `verona_model::id::ApprovalId`, never from text.
- Use `BilledTokens` and `Millis` in `Quota`.

## Tests

- `crates/verona-core/tests/`. `e2e` and `engine_api/decision_evaluation.rs`
  compile `crates/verona-testkit/tests/` sources. `wire_stdio` runs a child
  engine.
- `cargo test -p verona-core`
- `cargo clippy -p verona-core --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

# Agent notes: verona-core

The [root AGENTS.md](../../AGENTS.md) applies first.

## Ownership

- Own `Engine` in `crates/verona-core/src/api/engine.rs`, the session
  writer, loop, scheduler, scope tools, recovery and wire conversions.
- Update root `AGENTS.md` with any rule change in
  `crates/verona-core/tests/workspace_layout.rs` or
  `crates/verona-core/tests/conventions/`.
- Use `verona_types::tool_name` and registered `ToolOrigin`.
  Resolve modes via `Presented::resolve_mode`.

## Rules

- Journal only via `Session::commit`. Return `SessionError::HeadMoved`
  without retry. Journal a frozen request before sending it.
- Take a command's `Place` (`crates/verona-core/src/api/engine/order.rs`)
  before any await. Let answers and interrupts pass waiting commands.
- Choose a request's edit tools and search only in `select_tools`.
- Keep store calls, file locks, replay and processes off workers and outside
  `std::sync::Mutex` guards. Use `SessionReader::offload` in async code.
- Gate projects and `PackagePlan` with `SchedulerConfig::discovery_gate`.
- Use `PreparedPackages::bind_schema` and `RequestPreamble::with_native_input`.
- Bind modes with `FrozenPackages::register_tool` and
  `RequestPreamble::with_native_mode`.
- Bind executables through `PackagedTool`.
- Take journal times and ids from `SessionEnv`. Today
  `engine_command_id` (`crates/verona-core/src/api/engine.rs`) mints client
  command ids from `SystemIdGen` (no issue yet).
- Use `ProviderAdapter::dialect` for live requests and `recorded_dialect`
  for past ones. Never infer behavior from adapter ids.
- Bind views and commands with `CheckedTemplate`.
- Identify tools by registration or metadata, never just names.
  Use `RegisteredTool::builtin_files` for file access.
- Apply `redact::result` before journaling or spilling any `ToolResult`.
- Authorize evidence with `SessionReader::inspect_result`.
- Use only `StopReason::ends_turn` for completion.
- Log edit, capture, compare, hook, login and symbol-query failure kinds,
  without paths or causes.
- Carry `verona_log::Span::current()` across task and worker hops.
- Propagate `controls::read_object` and `read_stored_object` errors.
  Use `FrozenPackages::for_invocation`. Verify the preview epoch.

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
- `bazel test //crates/verona-core/...`
- `bazel build --config=lint //crates/verona-core/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

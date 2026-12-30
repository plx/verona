# Review notes: verona-tools

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-tools`.

- `ToolMeta` hints grant access. `read_only` lets a call run without asking and
  in plan mode (`Matcher::decide`, `crates/verona-permissions/src/matcher.rs`),
  and `ConcurrencyClass::Read` lets it run beside other reads (`ready_batch`,
  `crates/verona-core/src/scheduler/skills.rs`). `ToolMeta::default` stays
  `conservative()`. `Mounted::snapshot` (`src/source.rs`) replaces the hints of
  every tool from an `Untrusted` source with `conservative()`, and
  `attach_source` refuses an `Untrusted` source without a namespace.
- The registry's order comes from the derived `Ord` of `ToolOrigin` and the
  local name, never from registration order, so built-in tools stay first and
  provider prompt caches stay warm. A new or moved `ToolOrigin` variant changes
  that order for every session. ([registry docs](src/registry.rs))
- `ToolOrigin::qualify` and `prefix` use the shared grammar. Every namespace
  is a `ToolNamespace` even after deserialization. `MAX_NAME_BYTES` counts
  bytes of the full name.
  ([GLOSSARY.md](../../GLOSSARY.md#tool-names))
- A static family publishes together. Check the default schema pair,
  sharing across named modes, captured implementation, view compatibility
  and conservative extension metadata. Every preserved built-in retains
  its original implementation and file policy.
- A failed listing or a name collision leaves the registry as it was.
  `attach_source` subscribes before it lists, `install_snapshot` checks every
  name before it replaces anything, a failed refresh keeps the last good
  catalogue and stays pending, and `detach_source` keeps the host's own
  registrations.
- A native success must match its bound output contract before observers
  see it. An implementation cannot supply a stored receipt. Old results,
  including MCP values, retain their JSON bytes.
- These types are stored. Each operation's result object flattens a
  `ToolResult` (`RecordedResult`, `crates/verona-core/src/scheduler.rs`), and
  the transcript reads it back (`crates/verona-core/src/api/transcript.rs`).
  Epochs store `ToolDefinition` and `ToolMeta` (`RequestPreamble`,
  `crates/verona-core/src/prepare.rs`; `DeferredTools`,
  `crates/verona-context/src/tool_catalog.rs`). `ToolOrigin` and
  `ToolDefinition` feed the script stub fingerprint
  (`ToolStubs::from_registry`, `crates/verona-script/src/stubs.rs`). A new
  field uses `#[serde(default, skip_serializing_if = ..)]`, so old objects
  still decode and recorded fingerprints still match.
- A new `ToolContent` or `ClientRendering` variant, or a new `FileDiff` field,
  also changes the protocol mirrors (`ToolContent`, `Rendering` and `FileDiff`
  in `crates/verona-protocol/src/event.rs`) and the three conversions in
  `verona-core`: `result_blocks` (`loop.rs`), `output` (`api/transcript.rs`)
  and `scheduler/redact.rs`. Their matches name every variant, so the compiler
  asks for a new variant but not for a new `FileDiff` field.
- A tool parses its own arguments. The scheduler's `check_arguments`
  (`crates/verona-core/src/scheduler/arguments.rs`) checks calls against
  the presented schema for legacy calls. `verdict` uses
  `CompiledSchema::validate_or_repair`.
  A failed check refuses the call. If the schema cannot compile, the
  scheduler records the skip and the tool still has to check its inputs.
  Scope tools check their own proposals.
- For native contracts, require a successful `SchemaCache::native` binding
  and use `NativeSchema::validate`. Verify `SchemaSubset::project_native`
  preserves required inputs and leaves host validation intact. Run the shared corpus in
  `tests/native.rs` across boundaries. Check that literal values and
  unexpected keys cannot reach diagnostics, including through error sources,
  and that reference expansion is bounded before copying.
- A packaged helper returns a single, bounded, correlated document on
  stdout and exits successfully. Keep stderr out of the protocol. In
  `tests/exchange.rs` check that rejected input precedes launch and that
  diagnostics and `Debug` never include either payload. A domain failure
  and an interrupted or malformed response leave external effects unknown.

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
- Qualified names come only from `ToolOrigin::qualify` and `prefix`, and
  `register` and `attach_source` run `validate_namespace`. `MAX_NAME_LEN`
  counts bytes. Today `ToolOrigin::mcp` and `ToolOrigin::extension` accept any
  string, and about ten sites in other crates spell `mcp__` by hand
  ({{KEY:tool-namespaces}}). ([GLOSSARY.md](../../GLOSSARY.md#tool-names))
- A failed listing or a name collision leaves the registry as it was.
  `attach_source` subscribes before it lists, `install_snapshot` checks every
  name before it replaces anything, a failed refresh keeps the last good
  catalogue and stays pending, and `detach_source` keeps the host's own
  registrations. `remove_origin` drops those too, and only tests call it
  ({{KEY:dead-api}}).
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
  and `scheduler/redact.rs`. Today `#[non_exhaustive]` keeps the compiler from
  asking, and `result_blocks` drops a new variant ({{KEY:non-exhaustive}}).
- A tool parses its own arguments and does not assume that they passed its
  input schema. `src/validate.rs` says arguments are checked before a tool
  runs; today nothing on the call path calls `validate_or_repair`
  ({{KEY:tool-arg-validation}}).

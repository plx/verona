# Agent notes: verona-tools

The [root AGENTS.md](../../AGENTS.md) applies first.

## Ownership

- Owns the `Tool` trait, `ToolRegistry`, `ToolOrigin`, `ToolMeta`,
  `ToolResult`, `ToolContext`, `ToolSource` and schema checks. It knows no
  concrete tool; per-call values arrive type-erased in `EnvironmentHandle`.
- Build qualified tool names with `ToolOrigin::qualify` and `prefix`.
  Use the grammar in `verona_types::tool_name`.

## Rules

- `ToolMeta` hints grant access, so `ToolMeta::default` stays
  `conservative()` and an `Untrusted` source never keeps its own hints.
- Registry order is the derived `Ord` of `ToolOrigin`, then the local
  name. Adding or moving a variant reorders every session's tools.
- `ToolResult`, `ToolDefinition` and `ToolMeta` are stored, and
  `ToolOrigin` is hashed into script stub fingerprints: a new field is
  `#[serde(default, skip_serializing_if = ..)]`.
- Mirror new `ToolContent` and `ClientRendering` variants in the protocol.
  Match every variant explicitly in `verona-core` conversions.
- Parse the tool's own arguments. The scheduler calls
  `CompiledSchema::validate_or_repair` for legacy presented schemas it can
  compile (`crates/verona-core/src/scheduler/arguments.rs`). Scope
  tools check their own proposals.
- Bind with `SchemaCache::native` before publication. Use
  `SchemaCache::embedded_context` for full inputs,
  `embedded_prefix_context` for checked prefixes.
  Use `SchemaSubset::project_native` only for providers. Validate
  strictly. Omit instance data from diagnostics.
- Send one `Exchange::request`. Give `Exchange::finish` the observed exit
  and complete stdout. Treat all replies as untrusted.
- What `verona-core` must know about a tool goes in `ToolMeta`, or in a
  method of `Tool` if it depends on the call (`missing_path_text`).
  Declare file behavior with `ToolMeta::with_files` and read it through
  `RegisteredTool::builtin_files` (`crates/verona-tools/src/registry.rs`).
- Use `ToolRegistry::register_family` for static modes. Keep `NativeMode`
  distinct from model variants. Extensions get conservative hints.
  Preserve a built-in's file policy for every added mode.
- Check success in `ToolResult::after_call`. Only the scheduler writes
  `NativeResult`.
- Remove a source with `detach_source`, which keeps the host's own
  registrations.

## Types

- `ToolDefinition` here is not `verona_provider::request::ToolDefinition`.
  Use `BuiltinTool` for built-ins, `ToolName` for qualified names and
  `ToolNamespace` for extension and server names.
  The operation id is `verona_model`'s `OperationId`, and
  `mcp_description_id` is a `McpDescriptionId`.

## Tests

- `crates/verona-tools/tests/sources.rs` covers tool sources through the
  public registry; unit tests sit in `src/`.
- `bazel test //crates/verona-tools/...`
- `bazel build --config=lint //crates/verona-tools/...`
- A change to a stored or hashed type also runs
  `bazel test //crates/verona-core/... //crates/verona-script/...`.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).

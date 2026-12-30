# Glossary: verona-tools

Shared terms, including [tool names](../../GLOSSARY.md#tool-names), and the
Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Packaged exchange**. `Exchange` in
  `crates/verona-tools/src/exchange.rs` binds the host's operation and
  mode to one request for a helper. A `Response` carries a checked
  success or a `DomainError`. A protocol or execution failure has no
  accepted response. The supervisor owns any diagnostic stderr.

- **Origin**: where a registered tool came from, `ToolOrigin`
  (`crates/verona-tools/src/registry.rs`): `Builtin`, `Extension` with a
  namespace, or `Mcp` with a server name. It sets the qualified-name prefix
  and the registry order: built-in tools, then extensions, then MCP servers.
- A **namespace** is an extension's namespace or an MCP server's name.
  `ToolOrigin::extension` and `ToolOrigin::mcp` require a validated
  [`ToolNamespace`](../../GLOSSARY.md#tool-names).
- **Local name**: the registry's word for a
  [tool name](../../GLOSSARY.md#tool-names), `RegisteredTool::local_name`.
  A `ToolSource` is called by local name; `ToolRegistry::get` and
  `ToolRegistry::call` take the qualified name.
- **Source and source trust**: a `ToolSource`
  (`crates/verona-tools/src/source.rs`) lists definitions, runs calls and
  may announce catalogue changes; `attach_source` mounts it. `SourceTrust`
  decides whether its `ToolMeta` is kept. An `Untrusted` source gets
  `ToolMeta::conservative()` and needs a namespace.
- **Definition**: `ToolDefinition` (`crates/verona-tools/src/tool.rs`), the
  snapshot the registry takes once, at registration, under the qualified
  name. `verona_provider::request::ToolDefinition` is a different type: one
  tool declared in a canonical request.
- **Hints and concurrency class**: `ToolMeta`
  (`crates/verona-tools/src/meta.rs`), the four MCP annotation hints plus a
  `ConcurrencyClass`: `Read` calls may run together, a `Write` call runs
  alone. The default assumes the worst: destructive, open world, alone.
- **File access**. A built-in declares its `FileAccess` in `ToolMeta::files`
  (`crates/verona-tools/src/meta.rs`). It determines the `PathArgument`,
  changes to files, and whether a result needs the read filter.
  `RegisteredTool::builtin_files` checks the registration origin.
- A **native mode** binds one signature to the tool's captured
  implementation. `NativeMode` in `crates/verona-tools/src/tool/native.rs`
  carries the checked argument and success schemas, optional references
  and exposure policy. `ModeIdentity` records the resource label, mode
  and package revision. Only the default mode uses the bare local name.
- **Variant**: `ToolVariant`, a description and input schema for one
  [model family](../../GLOSSARY.md#model-id-and-model-family).
- **Result and error**: a `ToolResult` (`crates/verona-tools/src/result.rs`)
  means the call ran; `is_error` marks one that failed on its own terms. A
  `ToolError` means it could not run. The model sees both as a tool result,
  and reads an error's `Display` text. An error can keep the failure behind
  it, an `ErrorCause`, as its `source()`. That is for the host, and the
  model never sees it.
- A **native receipt** is the `NativeResult` in
  `crates/verona-tools/src/result/native.rs`. It binds a checked success
  or a reason for missing evidence to an operation and its chosen mode.
  Execution status, certainty about effects, scan completeness and
  evidence retention each answer a separate question.
- **Tool content and client rendering**: `ToolResult.content` holds
  `ToolContent`, this crate's own text, image and document blocks, not
  `verona-content` blocks. `ClientRendering` goes to the client only.
- **Environment handle**: `EnvironmentHandle`
  (`crates/verona-tools/src/context.rs`), a type-erased per-call value read
  with `ToolContext::environment_as`. It is often not an
  [environment](../../GLOSSARY.md#other-words-with-more-than-one-meaning):
  the file tools take an `Arc<dyn Environment>`, but `apply_patch` takes a
  `PatchAccess`, a sandboxed `shell` a `ConfinedShell`, a prompted
  `web_fetch` a `SummaryInput`, `ask_user` an `Arc<dyn QuestionHost>`, the
  plan tools a `Plan`, and `run_script` the channel
  `verona_script::tools::connect` installs.
- **Tool timeouts**: `ToolTimeouts`
  (`crates/verona-tools/src/context/progress.rs`), a tool's default and
  maximum run time, not counting time spent waiting for approval.
- **Validation and repair**: `CompiledSchema::validate_or_repair`
  (`crates/verona-tools/src/validate.rs`) checks arguments against the input
  schema and fixes common model mistakes. The scheduler
  (`crates/verona-core/src/scheduler/arguments.rs`) calls it for presented
  legacy schemas it can compile and records a skip when compilation fails. Scope
  tools check their own proposals.
- **Native contract**. `NativeSchema` in
  `crates/verona-tools/src/validate/native.rs` binds a checked document to a
  resource label, frozen revision and `SchemaBoundary`. The canonical form
  retains annotations and definitions. The inlined form expands reachable
  definitions. Both describe the same strict structural checks.
- **Native projection**. `SchemaSubset::project_native` in
  `crates/verona-tools/src/schema.rs` produces the provider's input and
  lists its missing keywords. `RequestPreamble::with_native_input` in
  `crates/verona-core/src/prepare/native.rs` records this projection beside
  the original contract for the epoch.
- **Inline limit**: `MCP_INLINE_LIMIT` (`crates/verona-tools/src/source.rs`),
  the 64 tools per MCP server declared inline. `verona-mcp` and
  `verona-core` defer the rest (`DeferredTools`,
  `crates/verona-context/src/tool_catalog.rs`).

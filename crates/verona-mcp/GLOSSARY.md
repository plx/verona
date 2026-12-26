# Glossary: verona-mcp

Shared terms, including [qualified tool names](../../GLOSSARY.md#tool-names)
and the MCP server's [snapshot](../../GLOSSARY.md#other-words-with-more-than-one-meaning),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Server name**: the key of a server declaration, a `String`. It is the
  `{server}` in `mcp__{server}__{name}`. `Servers::discover`
  (`crates/verona-mcp/src/config.rs`) checks it with `validate_namespace`
  before any launch. #767 adds a validated `ToolNamespace`.
- **Declaration and discovery**: `Servers::discover` merges declarations,
  later ones winning: the Claude state file's `mcpServers`, the project's
  `.mcp.json` (only in a trusted workspace), then `[mcp.servers.<name>]` from
  the execution settings. `enabled = false` or `disabled = true` turns a
  server off. A non-boolean flag is an error. Native settings that change
  only flags or filters keep the imported transport. If nothing declares the
  server, they start nothing and are an *unmatched entry*, an `UnmatchedEntry`
  in the inspection. An `env`
  key is an `EnvVarName`, and an invalid one rejects the declaration, as a NUL
  byte in an `env` value does.
- **Server inspection** through `Servers::inspect` returns an `Inspection` with
  one `InspectedServer` per name and the manifest diagnostics. Each record
  identifies the transport's `ServerSource`, checkout approval and effective
  enablement or `InvalidServer`, the error that discovery returns. That names
  the invalid key and where it is written, a `DeclaredAt`. A *pending error*,
  in `Inspection::pending_errors`, is the one that the approval of the checkout
  would bring for a server in use. `verona doctor` uses this view without
  connecting.
- **Tool filter**: `enabled_tools` and `disabled_tools` in a declaration,
  matched against the server's own tool names.
- **Endpoint**: `Endpoint` (`crates/verona-mcp/src/lib.rs`): `Stdio`, a
  program started without a shell and with host credential variables
  removed, `Http` with a checked `HttpEndpoint<McpServerUrl>` for
  Streamable HTTP, or `AuthorizedHttp` with an
  `AuthorizedEndpoint` (`crates/verona-mcp/src/authorization.rs`) that
  carries the host-approved OAuth grant. A stdio server declared in project
  or local configuration starts in the project root, one from another file
  in that file's directory, and any other in the host directory.
- **Source, health and lifecycle**: `McpSource` is one restartable
  connection behind the `ToolSource` interface. `Health` is `Connected`,
  `Disconnected` (the next call reconnects) or `Stopped`. A call is never
  replayed on a new connection. `Lifecycle` selects the handshake: a
  stateful `Initialize`, a stateless `Discover`, or `Auto`, which probes for
  `Discover` first.
- **Catalogue snapshot**: `Snapshot` (`crates/verona-mcp/src/catalog.rs`),
  one server's tool list, recorded under `mcp:<server>`: every offered
  definition, the resource tools, and the names the filter enables. Its
  names are server-local. `CacheScope` and `ttl_ms` come from the server's
  hints.
- **Description cap and id**: a model-facing tool description starts with an
  untrusted-content notice and is cut to `MAX_DESCRIPTION_BYTES` (4096 bytes).
  `ToolDefinition.mcp_description_id` is the `McpDescriptionId` of the
  original description and schemas, written as bare BLAKE3 hex. The permission
  matcher asks again when it changes.
- **Deferred tools**: `deferred_names` returns each server's tools past its
  first 64, which stay out of the preamble; see inline limit in the
  [verona-tools glossary](../verona-tools/GLOSSARY.md).
- **Resource tools and prompts**: a resource-capable server also gets
  `verona_list_resources` and `verona_read_resource` in its namespace.
  `McpSource::list_prompts` lists its prompts, which `verona-commands`
  registers as slash commands.
- **Elicitation**: a server pausing a tool call for form input
  (`crates/verona-mcp/src/elicitation.rs`). Forms are offered only when the
  call's environment handle is a `QuestionHost`.
- **Legacy callbacks**: `LegacyOptions` (`crates/verona-mcp/src/legacy.rs`)
  gives a stateful server roots and sampling (`Sampler`). Both are off by
  default and only the host turns them on.

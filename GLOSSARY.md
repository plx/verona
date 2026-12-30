# Glossary

One name and one type for each concept that crosses crates or that shares a
word with another concept. [Terms](#terms) defines the words.
[Types](#types) gives the type that carries each concept, and the issue that
will change it. The [data-model spec](docs/spec/data-model.md) defines the
session model; this file points to it instead of repeating it.

## How to use it

- Before you name a field, parameter or type, or add a type, find the
  concept here. Use the term's name and the type its row gives.
  [AGENTS.md](AGENTS.md) ("Types and shared definitions") says how to define
  a new one.
- A word with more than one meaning is listed once per meaning, each under
  its own name. Use that name, such as quota scope, not the shared word.
  Existing code is renamed only by the issue the entry names.
- An entry says what the code does today. Where that is not the intended
  rule, it names the issue that changes it. Until that issue lands, use the
  type the code uses now.
- Shared vocabulary types belong in `verona-types`. Each one's row in the
  [Types](#types) table names its file. The crate documentation
  (`crates/verona-types/src/lib.rs`) defines the two shapes of string
  newtype, which `string_id!` (a tagging name) and `validated_string!` (a
  validated string) generate. The issues in the Planned change column move
  types there.
- The generated ids that spec section 2 names are defined by `define_id!` in
  `verona_model::id` and stay there.
- When a concept is missing, and it crosses crates or shares a word with
  another concept, add a term in the same PR, and a row if it has a type.
- Cite a file and an item name, not a line number.
- Words that only one crate uses are in that crate's `GLOSSARY.md`. See
  [Crate glossaries](#crate-glossaries).

## How it stays current

- A PR that adds, moves, renames or retires a type in the Types table, or
  changes its text form, updates the row in the same PR. The PR that lands a
  planned change also updates the term and removes its issue from the
  Planned change cell.
- The conventions test enforces the table
  (`crates/verona-core/tests/conventions/rules/glossary.rs`, #726). It fails
  when the table does not parse, when a row's file is gone or no longer
  defines its type, and when a type that has a row is defined with `pub`
  anywhere other than the row's file and its allowed mirrors.
- It also fails when this file or a crate's `GLOSSARY.md` gives a path in
  backticks that starts with `crates/` and does not exist. It skips a path
  that holds a `*` or a placeholder such as `<crate>`.

## Terms

### Provider

"Provider" means four things. Registration keys, adapter ids and binding
namespaces each have a type in `crates/verona-types/src/provider.rs`.
`verona-provider` owns the quota scope.

- **Registration key**: the name a provider is registered and configured
  under, shared by the catalog, the credentials configuration and role
  preferences, such as `anthropic`. Type: `ProviderId`
  (`crates/verona-types/src/provider.rs`). The protocol's `Control` and
  `Durable::InvocationStarted` hold one but describe it to clients as a
  string. An adapter id becomes a registration key in one place,
  `primary_provider` (`crates/verona-core/src/roles.rs`): the loop
  registers the adapter it was started with under its adapter id, and
  readers name the provider of an invocation without a recorded resolution
  the same way.
- **Adapter id**: an adapter's own name, `AdapterInfo.id: AdapterId`
  (`crates/verona-provider/src/adapter.rs`), journaled as
  `InvocationInput.adapter_id: AdapterId`
  (`crates/verona-model/src/invocation.rs`). It names an adapter instance, not
  a wire format: `bedrock` lowers requests through the Anthropic lowerer, and
  `azure.<namespace>.<deployment>`
  (`crates/verona-provider-cloud/src/azure.rs`) through the OpenAI one.
  Code asks `ProviderAdapter::dialect` for the format instead.
  `model_config` (`crates/verona-core/src/roles.rs`) writes role params into
  `CanonicalRequest.extras` (`crates/verona-provider/src/request.rs`) under
  `WireDialect::extras_key`: `anthropic` for every Messages adapter and the
  adapter id otherwise ("Extras key" in the
  [verona-provider glossary](crates/verona-provider/GLOSSARY.md)). For the
  adapters the CLI registers, the adapter id and the registration key are the
  same text (`SUPPORTED` in `crates/verona-cli/src/settings/providers.rs`).
  `EstimatorRegistry::family_for` (`crates/verona-tokens/src/estimator.rs`)
  takes an `AdapterId`. Replay takes a recorded invocation's format from
  `InvocationInput.wire_dialect` and falls back to this id only for an
  input recorded without one (`recorded_dialect` in
  `crates/verona-core/src/scope_tools/materialize.rs`).
- **Binding namespace**: who may read provider-bound content (spec 4.5),
  `ProviderBinding.provider: BindingNamespace`
  (`crates/verona-content/src/block.rs`).
  Responses uses `BindingNamespace::for_adapter` to isolate each deployment.
  All Messages decoders use `ANTHROPIC_NAMESPACE` and all Gemini decoders
  use `GOOGLE_NAMESPACE`. A decoder writes the same name to
  `RawEvent.provider` (`crates/verona-provider/src/event.rs`). The
  same name, in the `provider` field of `NativePayload`, `OpaqueBlock`, the
  server tool blocks and `MediaSource::File`, says whose format the value is
  in, and a lowerer omits such a block when the name is not its own ("Format
  provider" in the [verona-content glossary](crates/verona-content/GLOSSARY.md)).
- **Quota scope** groups requests that count against one allowance.
  `RateLimitKey` joins a `QuotaScope` (`crates/verona-provider/src/ratelimit.rs`)
  with the URL origin and a hash of the credential. `HttpClient::execute_model`
  (`crates/verona-provider/src/http.rs`) and WebSocket admission share this
  key. `QuotaScope::for_adapter` uses the adapter id for generation and
  Responses compaction. Anthropic counts use `anthropic/count_tokens`.
  Vertex uses `vertex/{project}` across both publishers. Local decisions,
  SubQ and Jev use `local-decision`, `subq` and `openrouter` respectively.

### Configured HTTP endpoints

`HttpEndpoint<P>` (`crates/verona-types/src/endpoint.rs`) carries a parsed
URL and the policy its caller needs. All policies require HTTP(S), an
explicit host and no user name or password. The provider and OTLP policies
also reject queries and fragments.

| Policy | Use | Plain HTTP |
| --- | --- | --- |
| `ApiRoot` | Anthropic Messages, OpenAI and Open Responses, Chat Completions and local decisions | Any host, including a configured proxy |
| `TlsOrLoopback` | Gemini, Azure `ResourceOrigin` | Loopback only. Azure further requires an IP literal for HTTP and an Azure resource host for HTTPS |
| `LocalApiRoot` | Local discovery and local Chat Completions | Loopback only, including HTTPS. Both require a `/v1` root |
| `Otlp` | `OtlpEndpoint` for trace export | Any host |
| `SearchEndpoint` | SearXNG in `verona-tools-web`, with the web tools' text and host checks | Loopback only |
| `OAuthUrl` | OAuth authorization, device, token, verification and registration endpoints. Queries allowed | Loopback only |
| `HookUrl` | Native HTTP handlers. Queries allowed | Any host |
| `McpServerUrl` | Streamable HTTP servers. Queries and fragments allowed | Any host |

`EnvSnapshot::base_url` (`crates/verona-config/src/env_snapshot.rs`) returns
the provider's checked root or a `BaseUrlError` naming its variable.
`HttpEndpoint<ApiRoot>::for_policy` checks a stricter policy such as
`LocalApiRoot` on the already parsed URL.

### Model id and model family

- **Model id**: the provider's own name for a model, as its API expects it,
  such as `claude-opus-5-5`. Type: `ModelId`
  (`crates/verona-types/src/provider.rs`). A model id is unique only within
  its provider: `Catalog::get` takes a `ProviderId` and a `ModelId`, and
  also matches the model's `aliases`.
- **`provider/model`**: the text form of the pair in messages and
  configuration. Decision backend names split it at the first slash
  (`crates/verona-core/src/decisions/roles.rs`, docs/roles.md), so a model id
  may contain `/`. Within a model id, everything through the last slash is
  its routing prefix.
- **Model id parts**: the pieces of a model id that `ModelIdParts`
  (`crates/verona-types/src/model_id.rs`) reads, the one parser of model
  ids. In order: the **routing prefix** through the last `/`, such as
  OpenRouter's `anthropic/`; the **platform prefix**, dot-terminated words
  such as the `us.anthropic.` of the Bedrock profile
  `us.anthropic.claude-sonnet-4-6`; the **base id**, such as
  `claude-sonnet-4-6`; and, for a Claude id only, the **suffix**: a date
  (`-20251001`, `@20251101`), the `-latest` alias or a Bedrock version
  (`-v1:0`). The base id and suffix together are the id's **name**. A Claude
  id's name also has a **model line** (`opus`), a **version** (`4-5`) and a
  **date**, from `ClaudeParts`. `base_model_id`
  (`crates/verona-catalog/src/anthropic.rs`) returns the base id.
- **Model family**: the key that selects prompt and tool variants, such as
  `claude` or `gpt`. Type: `ModelFamily`
  (`crates/verona-catalog/src/family.rs`), a validated string.
  `ModelFamily::for_model_id` takes the first hyphen-separated part of the
  model id's name, after both prefixes, and maps `chatgpt` and the
  `o<digits>` reasoning models to `gpt`. It is not the tokenizer family,
  `TokenizerFamily` (`crates/verona-tokens/src/estimator.rs`).

### Session, project and workspace

- **Session**: spec sections 2 and 3.7. Type: `SessionId`. The `Journal` trait
  takes a `&SessionId`, and `StoredEvent.session` is a `SessionId`
  (`crates/verona-store/src/journal.rs`).
- **Project**: spec sections 2 and 3.7. The code has two project identities,
  each with a type of its own. Both have the form `<name>-<16 hex digits>`, or
  the 16 digits alone when the name part is empty.
  - **Project id**: `ProjectId` (`crates/verona-types/src/project.rs`), which
    spec-facing code names as `verona_model::id::ProjectId`. It names the data
    directory, `<data>/projects/<project_id>`.
    `ProjectSource::project_id` (`crates/verona-config/src/paths.rs`) derives
    it from the normalized origin URL, else from the repository root, else
    from the working directory. `ProjectDataPaths` holds the id and the
    directory. `StorageLayout::project_data_by_id` makes one from the name of
    a directory, for `verona usage --all`. The CLI journals the id as
    `SessionProjectAssigned.project_id`
    (`crates/verona-model/src/session.rs`; `assignment` in
    `crates/verona-cli/src/run/setup.rs`). A recorded id can be any string,
    such as `github.com/plx/verona`, so reading one checks nothing.
  - **Project key**: `ProjectKey` (`crates/verona-config/src/paths.rs`), which
    `project_key` makes from a path. No session records it. The key of a
    checkout's canonical root names its trust record. The personal settings
    file, `<config>/projects/<key>/config.toml`, is named by
    `ProjectIdentity::key` (`crates/verona-config/src/personal.rs`), the
    project key of the matching path in the main checkout. It is the same
    key except in a linked worktree.
  - For a project without a usable origin URL, `ProjectSource::project_id`
    gives the id the text of the key of the repository's root in its main
    checkout or, outside a repository, of the working directory. Nothing else
    turns a key into an id.
- **Workspace**: the set of directories the agent works in, `Roots`
  (`crates/verona-exec/src/env.rs`). Its primary root is the working
  directory that relative paths resolve against. A captured state of it is a
  `WorkspaceRef` (`crates/verona-model/src/workspace.rs`, spec 8.7). It is
  not the Cargo workspace.

### Session data model

The spec defines these. Their ids are in `verona_model::id`.

- **Scope** and **attempt**: spec section 6.
- **Epoch**: spec section 4.3.
- **Context entry**: spec sections 4.1 and 4.2.
- **Context revision**: spec section 5.
- **Checkpoint**: spec section 5. A file checkpoint is a different thing;
  see [Other words with more than one meaning](#other-words-with-more-than-one-meaning).
- **Sequence number**: `Seq`. It orders a session's history; ids and
  timestamps do not (spec 2).
- **Frontier**: the last journal event that a state, a reader, a
  preparation or an export takes into account (spec 13.1 and 16). Code
  holds it as an inclusive `Seq`, such as `SessionState.applied_through_seq`
  (`crates/verona-model/src/state.rs`). `SessionContinuedFrom.frontier`
  (`crates/verona-model/src/session.rs`) is the predecessor's, an
  `EventRef`. A frontier is not the journal's head, which is its last event
  now.
- **Turn**: spec section 2 says not to use "turn" as a storage identity. A
  user turn, a model invocation, a tool loop, a scope attempt and a context
  revision are different things. Name the one you mean.

### Native resources

An absolute **resource label** such as `@builtin//read:tool` identifies a
named target in a package under a logical root. A **resource reference**
may omit the root or both the root and package. Expand it in the declaring
package before comparing identities. The declaration gives the target its
kind. A **resource alias** such as `read` selects a public label in one
kind's namespace. Command syntax and tool modes stay outside the label.

### Tool names

- **Tool name**: the name a tool gives itself, `Tool::name`
  (`crates/verona-tools/src/tool.rs`). The registry accepts ASCII letters,
  digits, `_` and `-`.
- A **qualified tool name** is the name the model calls. `ToolName`
  (`crates/verona-types/src/tool_name.rs`) preserves every spelling.
  `ToolOrigin::qualify` (`crates/verona-tools/src/registry.rs`) produces
  `read` for a built-in tool, `{namespace}__{name}` for an extension and
  `mcp__{server}__{name}` for an MCP server. The registry accepts up to
  128 bytes (`MAX_NAME_BYTES`). `ToolName::parts` parses the spelling.
  The registry records the actual origin. For a static native mode the
  binder generates a name such as `read.matches`. Use the registered
  `NativeMode` to identify it. External tool names never parse as modes.
- A **tool namespace** identifies an extension or MCP server.
  `ToolNamespace` (`crates/verona-types/src/tool_name.rs`) accepts one
  or more ASCII letters, digits, underscores or hyphens. It rejects
  adjacent underscores and underscores at either end.
- **Built-in tool name**: `BuiltinTool`
  (`crates/verona-types/src/builtin_tool.rs`) names every tool that Verona
  registers as a built-in. `BuiltinTool::name` supplies the exact spelling
  and `BuiltinTool::from_name` recognizes it. Check the registry for the
  origin of a tool in a session.
- **Server tool name**: the name of a tool the provider runs,
  `ServerToolCallBlock.name: String` (`crates/verona-content/src/block.rs`),
  such as `web_search`. A server tool is not in the tool registry, but a
  registered tool may share its name: the harness's own `web_search` stands
  in when the provider's is not offered ("Hosted and harness web search" in
  the [verona-tools-web glossary](crates/verona-tools-web/GLOSSARY.md)).

### Tool call ids

- **Tool call id**: the provider's id for a call to a tool the harness runs,
  `ToolCallBlock.id` (`crates/verona-content/src/block.rs`).
  `ToolResultBlock.call_id` answers it. Type: `ToolCallId`
  (`crates/verona-types/src/tool_call.rs`), which the protocol re-exports as
  `verona_protocol::event::ToolCallId`. The harness mints a few for calls
  no model made, each beside the code that makes the call, such as
  `after_edit_check_call_id` (`crates/verona-core/src/scheduler.rs`).
- **Server tool call id**: the provider's id for a call to a tool it runs,
  `ServerToolCallBlock.id`. `ServerToolResultBlock.call_id` answers it.
  Type: `ServerToolCallId` (`crates/verona-types/src/tool_call.rs`).
- **Tool caller**: `ToolCaller.call_id` names the server tool call whose
  code made a harness tool call. It is a `ServerToolCallId`, not a
  `ToolCallId`.
- Provider wire structs keep both ids as `String`, as the provider's JSON
  has them. An adapter converts where it lowers and decodes.

### Operation, approval and command ids

- **Operation id**: `OperationId` (spec 2). The tool, exec, sandbox and MCP
  boundaries pass it typed, as `ToolContext::operation_id`
  (`crates/verona-tools/src/context.rs`) and `QuestionHost::ask`
  (`crates/verona-tools-session/src/ask_user.rs`) do. ACP sends its text as
  the tool call id (`crates/verona-acp/src/events.rs`).
- **Approval id**: `ApprovalId` (`crates/verona-types/src/approval.rs`) names
  one approval request; the answer names the same id. The question whether an
  operation may run has the operation id's text as its id, but the two are
  separate identities. A scope tool can ask a second question, about the
  change to the scope, and that one has an id of its own. The conversions are
  `From<OperationId>`, `OperationId::scope_change_approval` and, back to the
  operation, `OperationId::of_approval` in `crates/verona-model/src/id.rs`,
  which the engine, the sandbox and ACP share. `verona-protocol` re-exports
  the type as `verona_protocol::event::ApprovalId`.
- **Command id**: two types name a command.
  - `verona_model::id::CommandId` (`cmd_`) is generated.
    `Session::with_command` (`crates/verona-core/src/session.rs`) mints a new
    one each time it applies a client command, and the event envelope
    carries it.
  - `verona_protocol::command::ClientCommandId` is chosen by the client and
    can be any string. `verona-core` journals it in the envelope's extension
    field `client_command_id`, which `CLIENT_COMMAND_ID` names
    (`crates/verona-core/src/session.rs`, read back in
    `crates/verona-core/src/api/transcript.rs`). The JSON Schema and the
    TypeScript bindings call the type `CommandId`.

### Tokens

- **Baseline tokens**: `BaselineTokens` (`crates/verona-types/src/tokens.rs`),
  what a `verona-tokens` estimator gives for Verona's view of a request,
  offline and before calibration: `TokenEstimate.tokens`
  (`crates/verona-tokens/src/estimator.rs`), `InputEstimate.baseline`
  (`crates/verona-tokens/src/endpoint.rs`), the counts of `RequestCosts`
  (`crates/verona-core/src/prepare.rs`), and the budget of `fit_to_budget`.
- **Billed tokens**: `BilledTokens` (`crates/verona-types/src/tokens.rs`), in
  the provider's own units: what it reports in usage, what it bills, and what
  its limits are stated in, such as the catalog's `context_window`,
  `input_limit` and `output_limit` (`crates/verona-catalog/src/model.rs`),
  the pressure thresholds built from them, a role's `min_context`
  (`crates/verona-roles/src/role.rs`), and the request caps
  `OutputLimits.max_output_tokens` and `ReasoningControls.budget_tokens`
  (`crates/verona-provider/src/request.rs`). A count the provider did not
  report is `None`, not zero.
- **Request caps on the wire**: the Anthropic and OpenAI APIs take the
  request caps as 32-bit numbers, and the Gemini API takes them as signed
  32-bit numbers. Each lowerer narrows a cap once and refuses a count that
  does not fit rather than truncate it: `Violation::TokensOutOfRange`,
  `Rejection::TokensOutOfRange` and, for Gemini, `LowerError::Unsupported`.
  A role's `max_output_tokens` above `u32::MAX` is already a configuration
  error (`crates/verona-core/src/roles.rs`). A value between `i32::MAX` and
  `u32::MAX` passes that check, and a Gemini request that carries it is
  refused when it lowers.
- **Estimated tokens**: `InputEstimate.estimated`, a billed count. It
  predicts what the provider will bill: the baseline plus the overhead
  observed on a compatible earlier request, which is that request's reported
  input less its baseline. The overhead is additive, and
  `InputEstimate::at_baseline` applies it to another whole request. A negative
  overhead applies only as far as the content that both requests hold can
  account for it.
- Neither kind compares, adds or subtracts with the other. Convert with
  `InputEstimate::at_baseline` for a whole request,
  `BaselineTokens::as_uncalibrated_billed` for a whole request with no prior
  observation, and `BaselineTokens::as_marginal_billed` or
  `BilledTokens::as_marginal_baseline` for a difference, such as one added
  item or the room left under a budget. PR #518 fixed two bugs that mixed
  the kinds; with the types, both fail to compile.
- Provider and client `Usage`, `Quota.tokens` and invocation spans count
  `BilledTokens`. Provider wire fields convert once on input. Server tool
  requests count requests, and `UsageTotals` uses `u128` to sum billed
  tokens across invocations.
- `verona-model`'s `Measurement`, `PressureThresholds` and
  `TransitionCost.tokens_billed_again` stay `u64`, because spec 10.1 and 17
  give them as numbers and do not say which kind they hold; `verona-core`
  converts with `get()`.

### Bytes, characters and lines

- A byte count is `str::len`, in UTF-8 bytes. A character count is
  `str::chars().count()`, in Unicode scalar values. The read tool's `offset`
  and `limit` count lines (or PDF pages, or notebook cells), from 1.
- A **line number** counts from 1 and is a `LineNumber`. An inclusive range
  of lines, such as an attachment selection `path#L2-L7`, is a `LineRange`,
  which never ends before it starts. A count of lines, such as the read
  tool's `limit` or a `ReadWindow`'s `count`, is a plain integer. Where a
  stored or model-facing form writes 0 for "no line", the field is an
  `Option<LineNumber>` and keeps writing 0 (`SpillPage` in
  `crates/verona-context/src/spill.rs`). A truncation that left out no line
  is `ElidedLines::Empty` there, and keeps writing a last line one below its
  first.
- JSON Schema `maxLength` counts characters, so a limit that a tool's schema
  advertises with `maxLength` is checked in characters. `archive_search`
  (`crates/verona-context/src/archive.rs`) and `tool_search`
  (`crates/verona-context/src/tool_search.rs`) do this.
- **Byte size**: `ByteSize` (`crates/verona-types/src/byte_size.rs`), a
  count of bytes in a `u64`. Its `Display` is exact, in the largest unit
  that divides it: `32 KiB`, `1 MiB`, `1500 bytes`. A measured size, such
  as a file's length, may be written to one decimal through
  `ByteSize::approximate` (`1.5 KiB`); a limit never is. A buffer length
  comes from `ByteSize::to_usize`, which fails when the count does not fit.
  `ByteSize` serializes as a bare integer. The file tools' limits
  (`ReadLimits`, `GrepConfig`, `FileLimits`), `SpillLimits.max_bytes`,
  the byte limits in `AttachmentLimits`, the instruction snapshot's cap
  and the shell tool's output limit use this type (#774, #939).
  `SpillLimits.max_tokens` and `TextSize.tokens` count `BaselineTokens`.
  A limit kept as a `usize` buffer length, such as
  `MAX_BYTES` (`crates/verona-tools-patch/src/lib.rs`), is written through
  `ByteSize::from_len`. A message formats a limit from the value it
  enforces, never from a literal.
- A limit names its unit: a byte limit ends in `_BYTES` and a character
  limit in `_CHARS`, such as `DEFAULT_MAX_BYTES` and
  `DEFAULT_MAX_LINE_CHARS` (`crates/verona-tools-fs/src/read.rs`),
  `MAX_TEXT_BYTES` (`crates/verona-tools-fs/src/documents/pdf.rs`) and
  `MAX_TEXT_CHARS` (`crates/verona-tools-session/src/plan.rs`). A parameter
  does too: `Environment::read_prefix` takes `max_bytes` and
  `Environment::read_dir_prefix` takes `max_entries`
  (`crates/verona-exec/src/env.rs`). `MAX_NAME_BYTES`
  (`crates/verona-tools/src/registry.rs`) counts bytes and `MAX_SUMMARY_CHARS`
  (`crates/verona-permissions/src/approval.rs`) counts characters.

### Paths

A given path is a `PathBuf` or `&Path`.

- **Given path**: the path as a tool argument or a user wrote it, relative
  or absolute.
- **Absolute path**: a path that does not depend on a working directory, an
  `AbsolutePath` (`crates/verona-types/src/path.rs`). It keeps the spelling it
  was written with and is not canonical. A setting that holds it, such as a
  manifest in `permissions.skill_grants`, refuses a relative path where the
  setting is read. An entry of `instructions.external_imports` holds it too,
  or a path that starts with `~/`. The `cwd` of a client's `start_session` is
  one too.
- **Recorded working directory**: the directory that a session's journal says
  it works in, a `RecordedWorkingDirectory`
  (`crates/verona-model/src/session.rs`). A new one is made from an
  `AbsolutePath`. An old session, or one from another operating system, can
  hold any text, and the text is kept. Code that uses the directory takes it
  from `SessionInfo::working_directory`, which has none for such a text.
  The session catalog and `verona sessions` show the text.
- **Normalized path**: a path whose `.` and `..` components were removed
  from its spelling, without touching the file system. Building a
  `NormalizedPath` (`crates/verona-types/src/path.rs`) does it, for `Roots`
  and the permission matcher alike. The path may be relative, and it says
  nothing about where symbolic links lead.
- **Resolved path**: `Roots::resolve` or `Environment::resolve`
  (`crates/verona-exec/src/env.rs`). A relative path is joined onto the
  primary root and normalized, and the result must lie inside one of the
  roots. Nothing touches the file system. The result is a `ResolvedPath`,
  which only `Roots::resolve` makes. `FileStateTracker` and `FileWatch` take
  one for a file, so each spelling of a path finds the same record.
- **Physical or canonical path**: where the path leads with symlinks resolved.
  `Environment::physical_path` returns it before a mutation as a
  `PhysicalPath` (`crates/verona-exec/src/env.rs`), which only `verona-exec`
  can make, and `PathPolicy::check` returns it as `CheckedPath::canonical`
  (`crates/verona-permissions/src/paths.rs`). For a path that does not exist
  yet, the deepest existing ancestor is canonical. `CheckedPath`'s fields are
  private, so only `PathPolicy::check` and `check_after_unlink` make one. The
  patch tool compares the two as `Physical`
  (`crates/verona-tools-patch/src/lib.rs`), so neither can take a given path's
  place.
  `CanonicalPath` (`crates/verona-config/src/canonical.rs`) is the canonical
  path of something that was there when it was resolved. `ProjectIdentity`
  holds its root as one, and `PathBoundary` gives one to command and skill
  discovery for each path that it finds.
- **Discovery gate**: `DiscoveryGate` (`crates/verona-config/src/boundary.rs`),
  the host's read check on a definition as found and its `CanonicalPath`.
  `SchedulerConfig::discovery_gate` uses the read rules for startup instructions
  on project skills, commands and agent profiles.
- **Link hop**: one path that resolving a path passes through, a `Hop`
  (`crates/verona-types/src/links.rs`): the path as spelled, each symbolic
  link, where each link points, and where the path finally leads. `LinkWalk`
  reports them, and every path policy checks each one. `CheckedPath::route`
  holds the names they gave a path that the permission policy allowed.
- **Visible path**: a path the model may see. `PathVisibility`
  (`crates/verona-tools-fs/src/visibility.rs`) is the one filter that decides,
  and every tool that takes or lists a path asks it. Its simplest form, and
  the only one today, is a list of ignore files, `visibility.ignore_files`.
  What a file checkpoint leaves out is a separate question with a list of its
  own, `checkpoints.ignore_files`
  (`crates/verona-config/src/ignore_files.rs`). Both match with
  `IgnorePatterns` (`crates/verona-config/src/ignore_patterns.rs`).
- **Display path**: the path shown to the model, from `Roots::display`
  (`crates/verona-exec/src/env.rs`). A path under the primary root is shown
  relative to it with `/` separators, the root itself as `.`, and any other
  path absolute. Every tool that names a workspace path uses it, and
  `EnvError::describe` uses it for the paths in an error. The model reads it in
  a refusal too, while the record of the refusal keeps the absolute path
  (`crates/verona-core/src/scheduler/refusal.rs`). A message may instead
  repeat a path as the model wrote it.
- **Checkpoint path**: `CheckpointPath`
  (`crates/verona-checkpoint/src/snapshot.rs`), a workspace-relative path
  that a file checkpoint stores: plain names only, and no `.git` component in
  any letter case. A stored snapshot is checked the same way when it is read.
- **Config root and working directory**: the config root is the enclosing git
  root, or the working directory when there is none. A failed search for the
  root is an error and not a missing repository. It is a `ConfigRoot`
  (`crates/verona-types/src/path.rs`), and only
  `verona_instructions::config_root` makes one. Project configuration,
  commands, hooks and workspace trust are read from the config root, not the
  working directory; PR #487 fixed a lookup that used the working directory.
  Agent files and skills are found in each directory from the working
  directory up to the config root (`SearchPlan`,
  `crates/verona-instructions/src/discover.rs`).

### Front matter

YAML between two `---` lines at the top of a Markdown file. It holds the
settings of a command, an agent or a skill, and the text below it is the
body. `FrontMatter::split` (`crates/verona-types/src/front_matter.rs`)
separates them. The crate that reads the file parses the YAML and decides
whether it may be missing, as it may in an imported Claude command.

### Digests

All are 32-byte BLAKE3 digests. The one digest type is `Blake3Digest`
(`crates/verona-types/src/digest.rs`). It has two text forms, and code names
the one it writes: bare hex, 64 lowercase hex digits (`to_hex`,
`from_hex`, and its `Display`, `FromStr` and serde), and prefixed, `blake3:`
followed by the same digits (`to_prefixed`, `parse_prefixed`, and
`#[serde(with = "verona_types::digest::prefixed")]`). A type that wraps one
converts with `as_digest` and `From`, never by copying bytes.

- **Object reference**: `ObjectRef` (`verona_model::id`, spec 3.2), a
  `Blake3Digest` written in the prefixed form. `as_digest` returns the
  digest, and `From` converts both ways. `TemplateDigest`
  (`crates/verona-prompt/src/template.rs`), the digest of a template's
  source, wraps one the same way and uses the same form.
- **Auxiliary preamble digest**: `PreambleDigest`
  (`crates/verona-tokens/src/endpoint.rs`), the prefixed digest of the
  serialized preamble that replaces the epoch's system blocks and tools.
  Calibration compares the stored digest in `preamble_override`. Ordinary
  requests omit the field.
- **Store digest**: the `Blake3Digest` that addresses an object, written as
  the bare hex. It names the object's file: `FsObjectStore::object_path`
  uses the first two digits as a directory. `ObjectMeta::object_ref`
  (`crates/verona-store/src/objects.rs`) gives the journal's reference to a
  stored object.
- **Spill handle**: `SpillHandle` (`crates/verona-types/src/digest.rs`),
  written `spill:` followed by the store digest's 64 hex digits; parsing also
  accepts the bare digest. The model reads spilled output with it. A session
  bundle follows only the `spill:` form to the stored output
  (`crates/verona-store/src/bundle/edges.rs`).
- **Content digest**: the `Blake3Digest` of some text or file contents. It
  keys `CountCache` (`crates/verona-tokens/src/cache.rs`) and records what a
  file tool saw (`FileSnapshot.digest`, `crates/verona-tools-fs/src/state.rs`).
  Neither use is serialized. A frozen attachment stores
  `Attachment.source_digest` (`crates/verona-prompt/src/attachments.rs`) as
  bare hex for a complete file or HTTP response. It covers the original
  bytes before decoding, selection or preview limits. A clipped source or
  directory listing has a null digest.
- **Login capture digest**: `LoginCaptureDigest`
  (`crates/verona-exec/src/login.rs`) wraps the `Blake3Digest` of the
  version prefix, session id text, encoded working directory and private
  capture bytes, separated by NULs. `LoginSnapshot::Captured` stores it
  as bare hex. The same digits name the owner-only file.
- **MCP description id**: `McpDescriptionId`
  (`crates/verona-types/src/fingerprint.rs`), the `Blake3Digest` of an MCP
  tool's original description and schemas, written as the bare hex. A
  remembered MCP approval names it, so it covers only the description the
  person approved. It is stored as `mcp_description_id` on `Rule`
  (`crates/verona-permissions/src/rule.rs`), in configuration and in the
  journal, on `ToolDefinition` (`crates/verona-tools/src/tool.rs`), and in
  the epoch preamble. Reading any of them rejects a malformed id.
- Other digests are written in the prefixed form: an instruction file's and
  an instruction snapshot's (`InstructionFile.digest` and
  `InstructionSnapshot.digest`, `crates/verona-instructions/src/snapshot.rs`),
  and a session bundle's trailer (`content_digest`,
  `crates/verona-store/src/bundle.rs`), a hash of the bundle rather than the
  address of an object.
- **Search endpoint digest**: `SearchEndpointDigest` in
  `crates/verona-tools-web/src/search.rs` covers the parsed fallback URL's
  bytes. The epoch stores the 32 integers, or `null` for no fallback.
- **Script stub fingerprint**: `StubFingerprint` in
  `crates/verona-script/src/stubs.rs` covers each tool's origin, local name,
  definition and generated declaration in registry order. The epoch uses
  bare hex. A typed runtime snapshot uses the same 32 bytes.
- **Evaluation job id** (#1002) is a `JobId`
  (`crates/verona-decision/src/eval/run.rs`). `Identity::job_id` hashes
  the compact JSON of one experiment's identity. The input, rendered
  state, ordered questions, policy, plan freeze, optional request hash and
  ledger line checksum use `Blake3Digest`. Each uses 64 lowercase hex digits.
  A shadow observation keeps its event id until export verifies the request
  and joins it to an offline job.
- **Request id digest**: the `Blake3Digest` of a `ProviderRequestId`'s text.
  An evaluation ledger writes it as bare hex under the key `request_id` of a
  SubQ attempt, in place of the id (`LedgerAttempt`,
  `crates/verona-decision/src/eval/run.rs`).

### Time

- **Instant**: a moment in wall-clock time, `Timestamp`
  (`crates/verona-types/src/time.rs`, spec 3.2): milliseconds since the Unix
  epoch, UTC. `verona_model::refs::Timestamp` names the same type. Its
  helpers convert from `SystemTime` and to and from whole Unix seconds,
  add a `Duration` and measure the `Duration` between two instants, each
  with a stated rule at the ends of its range. Use them instead of
  arithmetic on milliseconds. A field named for its unit, such as
  `DurableEvent.recorded_at_ms` (`crates/verona-protocol/src/event.rs`)
  and the decision observation's `started_ms`
  (`crates/verona-decision/src/eval/run.rs`), holds a `Timestamp` and
  keeps its name and its number. A value stored in whole seconds, such as
  the OAuth record's `expires_at` (`crates/verona-credentials/src/oauth.rs`)
  and `--stop-unix` (`crates/verona-cli/src/decision_eval.rs`), stays
  seconds where it is stored and becomes a `Timestamp` where it is read.
- **Clock**: the `Clock` trait (`crates/verona-types/src/time.rs`). Code
  that records or compares instants takes a `&dyn Clock` or
  `Arc<dyn Clock>` from its caller. `SystemClock` reads the system's wall
  clock and is the only sanctioned way to read it for a timestamp; a host
  makes one and passes it down, and `verona-model` and `verona-content`
  never name it. `ManualClock`, beside it, returns what it was set to, for
  tests in any crate; `TestClock` (`crates/verona-testkit/src/golden.rs`)
  is the fixture clock. A `SessionEnv` and a `ProjectStore` each hold one,
  and `SessionEnv::for_project` shares the store's. So do the leaf types
  that read the time, each defaulting to `SystemClock`: `HttpClient` for
  `retry-after` dates and rate-limit resets, `Bedrock` for `retry-after`
  dates, `OAuthAccount` and the MCP `TokenStore` for token freshness,
  `OAuthAccount` also for a device code's lifetime, which the `oauth2` crate
  measures in wall-clock time, and `CatalogCache` for the cached catalog's
  age.
- **Duration**: `std::time::Duration` in code.
- **Configured duration**: a duration that configuration or a tool argument
  writes as a whole number, with the unit in the key: `Millis<MIN, MAX>`
  for a `_ms` key and `Secs<MIN, MAX>` for a `_secs` key
  (`crates/verona-types/src/duration.rs`). The bounds are the range the
  setting accepts, such as `Millis<1, 60_000>` for `[decision.jev]
  timeout_ms` (`crates/verona-decision/src/jev.rs`) and `Secs<1>` for a
  hook's `timeout_secs` (`crates/verona-hooks/src/config.rs`). Reading the
  value checks them, so a consumer never checks the range again; it calls
  `duration()`. Settings that share a range share a type, as `SubqTimeout`
  (`crates/verona-decision/src/subq.rs`) serves `[decision.subq]` and
  `verona decision-eval --timeout-ms`. A limit set per tool is checked by
  the tool, as the shell tool checks its `timeout_ms` against its maximum
  (`crates/verona-exec/src/shell_tool.rs`). Not every name carries its unit:
  the Claude hook setting `timeout` holds fractional seconds as an `f64` in
  Claude's own format (`crates/verona-hooks/src/config/claude.rs`).
  `Quota.elapsed_ms` (`crates/verona-core/src/budgets.rs`) and the MCP
  catalogue lifetime `Snapshot.ttl_ms` (`crates/verona-mcp/src/catalog.rs`)
  use the full range of `Millis`, including zero. The keys remain
  `elapsed_ms` in budget settings and `ttlMs` in snapshot JSON.
- Timestamps never decide order; `Seq` does (spec 2).
- **Elapsed time**: a deadline or a measured span is monotonic, not a
  `Timestamp`. Code that runs on a tokio runtime, including its blocking
  pool, reads `tokio::time::Instant`, so a test that pauses time controls
  it, as `AgentLoop::send_owned_with_retry` (`crates/verona-core/src/retry.rs`)
  does for each attempt's `elapsed`. A wait that blocks its thread on
  `thread::sleep`, `recv_timeout` or a socket timeout keeps
  `std::time::Instant`, which those follow: the OAuth browser callback
  (`crates/verona-credentials/src/oauth/browser.rs`) and the credential
  helper (`run_helper`, `crates/verona-credentials/src/resolve.rs`).

### Money

- **Amount**: a number of US dollars, `Usd`
  (`crates/verona-types/src/money.rs`), finite and not negative. A catalog
  cost (`Pricing::token_cost_usd` and `UsageTotals.cost_usd`,
  `crates/verona-catalog/src/usage.rs`), a decision backend's charge
  (`DecisionUsage.cost_usd`, `crates/verona-decision/src/backend.rs`) and a
  reference estimate (`Observation.estimated_usd`,
  `crates/verona-decision/src/eval/run.rs`) are amounts. A cost that is
  unknown, or too large for an `f64`, is `None`, never zero.
- **Rate**: a price in US dollars per million tokens, `UsdPerMTok`, also
  finite and not negative. `Pricing` (`crates/verona-catalog/src/model.rs`)
  holds rates, `UsdPerMTok::cost` prices a billed token count, and
  `SubqUsage::REFERENCE_RATE` (`crates/verona-decision/src/subq.rs`) is
  SubQ's reference price.
- **Micro-USD**: whole millionths of a US dollar, `MicroUsd`, the unit of the
  `cost_microusd` budget (`Quota`, `crates/verona-core/src/budgets.rs`).
  `Usd::floor_micro_usd` rounds an amount down to whole micro-USD.
- Money names carry their unit, as in `cost_usd` and `cost_microusd`, and
  each serializes as the bare number it holds. A provider's wire struct, such
  as Jev's `Usage` (`crates/verona-decision/src/jev.rs`), keeps its `f64` and
  converts it to a `Usd` where it is decoded.

### Logging

See [Add a diagnostic](docs/logging.md) for the contributor workflow.

- A **loggable value** opts in through `Loggable`
  (`crates/verona-log/src/lib.rs`). Its policy governs when the approved
  representation may appear and what replaces it when hidden. Credentials
  stay outside this trait. A [derived representation](crates/verona-log/README.md#derive-an-approved-representation)
  checks each included field under its own policy.
- A **logging context** fixes the privacy settings for a projection.
  The process starts strict. Only a [standalone development terminal](docs/user-guide.md#private-values-in-development)
  can request private fields with `verona_types::LOG_PRIVATE_ENV_VAR`.
  A **log projection** contains only the
  approved text, a native scalar or a replacement. See the
  [logging glossary](crates/verona-log/GLOSSARY.md#terms) for limits.
- A [reviewed label](crates/verona-log/README.md#reviewed-metadata) is a
  public provider or model spelling selected by `ModelLabels`. The raw
  registration and model IDs stay private by default.
- The **content target** (`verona_types::CONTENT_TARGET` in
  `crates/verona-types/src/logging.rs`) is reserved. Checked events cannot
  select this prefix. Telemetry drops events on it at every log level.

### Secrets

- **Secret**: a value that grants access, such as an API key or an OAuth
  access or refresh token. No secret type shows its value through `Display`
  or `Debug`, and a secret never sits in a `String` field of a type that
  derives `Debug` (AGENTS.md).
- `Secret` (`crates/verona-types/src/secret.rs`) carries a key or token from
  resolution to `Credentials::ApiKey` or `Credentials::BearerToken`. Its
  `secrecy::SecretString` zeroes its storage on drop. Read it through
  `ExposeSecret::expose_secret`. It implements neither `Display` nor
  `Serialize`. Its `Debug` prints the shared `REDACTED` marker, `[REDACTED]`.
- `ProxyConfig::Url` (`crates/verona-provider/src/http.rs`) holds a proxy
  address as `Secret`, because it can have a user name and password.
- `CredentialHeader` (`crates/verona-provider/src/http.rs`) builds a sensitive
  header from a nonblank secret, either raw or with the `Bearer ` prefix.
- The OAuth `Record` (`crates/verona-credentials/src/oauth.rs`) holds
  access and refresh tokens as `Secret`. Its field serializers preserve
  the native vault's JSON strings.
- The host gives Monty a `SnapshotKey` dedicated to authenticating script
  snapshots. Clones share one allocation. The last drop zeroes its storage.
- `Scrubber` (`crates/verona-types/src/secret/scrubber.rs`) stores literal,
  JSON-escaped and `Debug`-escaped spellings as `Secret`. A named credential
  may have any nonblank length. An inferred value needs at least eight bytes.
  Telemetry's `SecretList` shares one scrubber behind a lock. Log sinks call
  `Scrubber::redact_log` to include checked strings before and after human
  field quoting. The cassette `Redactor` uses a separate copy for each
  exchange, including binary bodies.
  Each type's `Debug` shows only a count for its secrets.
- `StreamScrubber` checks the original bytes across chunk boundaries.
  The longer of the marker and the longest spelling bounds its lookahead.
  It emits complete scrubbed chunks in order.
- `string_id!` and `validated_string!` are not for secrets: both derive
  `Debug` and display the value.

### Error messages and chains

- An error's **message** is its `Display`. It describes only its own layer
  and leaves out the error that `source()` returns (AGENTS.md).
- Its **chain** is the message and then each source's message, joined by
  `: `. anyhow's `{:#}` prints the chain of an `anyhow::Error`, and
  `ErrorChain` (`crates/verona-types/src/error.rs`) prints the chain of any
  other error.
- Some dependencies, such as `rusqlite`, write a cause into the message and
  also return it from `source()`, so the chain shows it twice. Hold such an
  error in a `ForeignError` (`crates/verona-types/src/error.rs`), which shows
  the cause once.
- Text from an untrusted checkout can hold characters that control a
  terminal or change the direction of the text around them. `Escaped`
  (`crates/verona-types/src/escape.rs`) shows them as escapes. It can also
  hold a dependency's error whose message quotes such text. A log line
  escapes the same characters.

### Other words with more than one meaning

- **Attempt**: a scope attempt (spec 6, `AttemptId`); or one try of a
  provider request under a `RetrySchedule`
  (`crates/verona-provider/src/retry.rs`), which the engine records as a
  `TransportAttempt` (`crates/verona-core/src/retry.rs`).
- **Cache**: the provider's prompt cache, which `CacheBreakpoint`
  (`crates/verona-provider/src/request.rs`) marks and
  `crates/verona-context/src/cache.rs` places; the token count cache
  (`CountCache`, `crates/verona-tokens/src/cache.rs`); or the cached
  models.dev download (`CatalogCache`,
  `crates/verona-catalog/src/refresh.rs`).
- **Catalog**: the model catalog, `Catalog`
  (`crates/verona-catalog/src/model.rs`), which looks models up by provider
  and model id; or the project catalog, `Catalog`
  (`crates/verona-store/src/catalog.rs`), the derived index of a project's
  sessions in `catalog.db` (spec 3.7). Code also calls a frozen list of
  skills or tools a catalog: an epoch's skills (`Snapshot`,
  `crates/verona-skills/src/snapshot.rs`), an MCP server's tools
  (`crates/verona-mcp/src/catalog.rs`), and an epoch's
  declared and deferred tools (`crates/verona-context/src/tool_catalog.rs`).
- **Ceiling**: managed policy's limits on every other permission layer
  (`Ceiling`, `crates/verona-permissions/src/rule.rs`); the host's
  `permissions.skill_grants` entry that caps what one skill may request
  (`Policy`, `crates/verona-skills/src/grants.rs`); or the most permissive
  permission mode a host or parent allows (`PermissionMode::limited_by`,
  `crates/verona-types/src/permission.rs`).
- **Checkpoint**: a context checkpoint (spec 5, `CheckpointId`); or a file
  checkpoint, a snapshot of workspace files in a private Git object database
  (`crates/verona-checkpoint/src/snapshot.rs`, spec 8.7). Rewinding a
  context never restores files.
- **Command**: a client command (`Command`,
  `crates/verona-protocol/src/command.rs`), a slash command
  (`verona-commands`) or a shell command (`verona-exec`).
- **Compaction**: the engine's context compaction, run under the
  `compaction` role (`crates/verona-context/src/compaction.rs`); or a
  Responses server compacting its own window (`Compaction`,
  `crates/verona-provider-compat/src/responses/compact.rs`).
- **Decision**: the permission matcher's allow, ask or deny for one call
  (`Decision`, `crates/verona-permissions/src/matcher.rs`); a person's
  answer to an approval request (`ApprovalDecision`,
  `crates/verona-permissions/src/approval.rs`); a kind of choice whose
  approval mode is set on its own (`DecisionKind`,
  `crates/verona-model/src/control.rs`, spec 7); or a decision model's
  answer at a decision point (`crates/verona-decision/src/mode.rs`).
- **Decision context** (`Context` in `crates/verona-core/src/decisions/context.rs`)
  holds the capped sections and omission information captured for a decision
  backend. The [logging context](#logging) controls privacy during rendering.
- **Dialect**: the wire format an adapter speaks for a model (`WireDialect`,
  `crates/verona-provider/src/adapter.rs`), which an invocation input
  records in the journal as `verona_model::invocation::WireDialect`
  (`crates/verona-model/src/invocation.rs`); the structured-output grammar
  (`Dialect`, `crates/verona-provider/src/output_schema.rs`); the kind of
  local server (`LocalServer`,
  `crates/verona-provider-compat/src/chat/local.rs`); or the language of a
  structural search (`Dialect`, `crates/verona-tools-fs/src/structural.rs`).
- **Environment**: an execution environment, where tools act (the
  `Environment` trait, `crates/verona-exec/src/env.rs`), or the process
  environment and its variables. A tool's `EnvironmentHandle`
  (`crates/verona-tools/src/context.rs`) holds whatever per-call value the
  tool needs, which is often not an execution environment. `SessionEnv`
  (`crates/verona-core/src/session.rs`) is a session's journal, object
  store, id source and clock.
- **Grant**: a permission recorded in the journal for the session or one
  attempt (`Grant`, `crates/verona-model/src/control.rs`, spec 12.1). Its
  `permits_ref` object is a remembered approval rule (`ToolGrant`,
  `crates/verona-core/src/scheduler.rs`), a skill's `Permit`
  (`crates/verona-skills/src/grants.rs`) or a command's tool grant
  (`CommandGrant`, `crates/verona-core/src/commands.rs`). An OAuth grant is
  the tokens an issuer gave (`OAuthAccount`,
  `crates/verona-credentials/src/oauth.rs`), and a sandbox `WriteGrant`
  (`crates/verona-sandbox/src/escalation.rs`) is the one directory an
  approved shell retry may also write.
- **Head**: the last event of a session's journal, a `Seq`
  (`Journal::head`, `crates/verona-store/src/journal.rs`); the selected
  context revision, a `RevisionId` (`SessionState.head_revision_id`,
  `crates/verona-model/src/state.rs`); or the last entry of a path, an
  `EntryId` (`ContextRevision.head`, `crates/verona-model/src/revision.rs`).
  Both the journal and context transitions check an expected head:
  `Journal::append` takes a `Seq`, and `TransitionDraft.expected_head`
  (`crates/verona-model/src/transition.rs`) is an `Option<RevisionId>`.
- **Layer**: a configuration layer (`Layer`,
  `crates/verona-config/src/layer.rs`); the coarser layer the journal
  records for it (`ConfigLayer`, `crates/verona-model/src/control.rs`),
  mapped in `crates/verona-core/src/controls.rs`; or the layer a permission
  rule came from (`Layer`, `crates/verona-permissions/src/rule.rs`).
- **Lock**: an advisory lock on an open file, which other processes see,
  held as a `FileLock` (`crates/verona-config/src/lock.rs`) that unlocks the
  file when dropped; or a mutex inside one process. A session's
  [writer lease](crates/verona-store/GLOSSARY.md) is a file lock.
- **Mode**: the permission mode, `default`, `accept-edits`, `plan` or
  `bypass` (`PermissionMode`, `crates/verona-types/src/permission.rs`, which
  the client protocol and the `--permission-mode` flag mirror); the approval
  mode of one kind of decision (`ApprovalMode`,
  `crates/verona-model/src/control.rs`); how a
  decision point shares control with the LLM (`DecisionMode`,
  `crates/verona-decision/src/mode.rs`); or when the model sees new
  language-server diagnostics (`diagnostics::Mode`,
  `crates/verona-lsp/src/diagnostics.rs`).
- **Offset**: the read tool's `offset`, the first line, PDF page or notebook
  cell to return, which `Request::new` (`crates/verona-tools-fs/src/read.rs`)
  checks into a `LineNumber`; grep's `offset`, how many results to skip
  (`crates/verona-tools-fs/src/grep.rs`); or a byte offset, how many bytes
  come before, as in the spill reader's `offset`
  (`crates/verona-core/src/scheduler/spill_reader.rs`), `ReadWindow::Bytes`
  and `SpillPage.offset` (`crates/verona-context/src/spill.rs`). Only the
  read tool's counts from 1 and is a line number. The others are skip
  counts: 0 skips nothing.
- **Outcome**: what a scope attempt produced (spec 9.1, `Outcome`,
  `crates/verona-model/src/outcome.rs`); why a command ended (`Outcome`,
  `crates/verona-exec/src/process.rs`); what a hook handler returns
  (`Outcome`, `crates/verona-hooks/src/handler.rs`); how a telemetry span
  ended (`Outcome`, `crates/verona-telemetry/src/span.rs`); or what later
  happened to a tool call in a decision-evaluation case (`Outcome`,
  `crates/verona-decision/src/eval.rs`).
- **Plan**: the session's task list (`Plan`,
  `crates/verona-tools-session/src/plan.rs`), which `update_plan` replaces;
  plan mode, the permission mode that denies every tool that is not
  read-only (`PermissionMode::Plan`,
  `crates/verona-types/src/permission.rs`), which `submit_plan` asks to
  leave; or a decision-evaluation run specification (`Plan`,
  `crates/verona-decision/src/eval/run.rs`).
- **Projection**: one rendering of an outcome at one level of detail
  (`Projection`, `crates/verona-model/src/outcome.rs`, spec 9.1); or a view
  derived from the journal and rebuilt from it, such as the session state
  (`crates/verona-model/src/state.rs`), the store's projection tables
  (`crates/verona-store/src/projections.rs`) and the project catalog.
- **Retention**: how long a context entry stays on the path (`Retention`,
  `crates/verona-model/src/entry.rs`); or data retention, how long a provider
  keeps prompts and output to serve a model (`Catalog::data_retention`,
  `crates/verona-catalog/src/model.rs`), and the user's policy on it
  (`RetentionPolicy`, `crates/verona-roles/src/prefs.rs`).
- **Role**: the author of an item, `user`, `assistant` or `system` (`Role`,
  `crates/verona-content/src/item.rs`, with other `Role` enums in
  `crates/verona-provider-anthropic/src/wire.rs` and
  `crates/verona-commands/src/registry/mcp.rs`); or a named role that
  selects a model, such as `main` (`RoleId`,
  `crates/verona-types/src/role.rs`).
- **Runtime**: a script backend (the `Runtime` trait,
  `crates/verona-script/src/lib.rs`); the container or micro-VM runtime of a
  mounted environment (`Runtime`, `crates/verona-exec/src/mounted.rs`); or
  the Tokio runtime that runs async code.
- **Scope**: a scope in the spec's sense (section 6, `ScopeId`); an OAuth
  scope (`crates/verona-credentials/src/oauth.rs`); the quota scope above;
  where an instruction file came from, `user` or `project`
  (`InstructionScope`, `crates/verona-instructions/src/discover.rs`); or
  how long a grant lasts, the session or one attempt (`GrantScope`,
  `crates/verona-model/src/control.rs`).
- **Scope text origins** identify the model tools and repair checks that
  wrote scope text. The transcript and inspector use `ScopeTextOrigins`
  (`crates/verona-core/src/api.rs`) to recognize their recorded encodings.
- **Snapshot**: a record of what existed at one moment, under several
  types: a file checkpoint (`Snapshot`,
  `crates/verona-checkpoint/src/snapshot.rs`); the instruction files loaded
  (`InstructionSnapshot`, `crates/verona-instructions/src/snapshot.rs`);
  the skills available to an epoch (`Snapshot`,
  `crates/verona-skills/src/snapshot.rs`); an MCP server's tool list
  (`Snapshot`, `crates/verona-mcp/src/catalog.rs`), which a
  `snapshot.recorded` event references (`SnapshotRecorded`,
  `crates/verona-model/src/event.rs`), as such events reference each
  instruction load; a paused script interpreter
  (`Snapshot`, `crates/verona-script/src/lib.rs`); or the models.dev copy
  compiled into the model catalog (`SNAPSHOT_JSON`,
  `crates/verona-catalog/src/snapshot.rs`), which is not a session's frozen
  catalog.
- **Source reference**: a typed reference to a journal event, context entry,
  object or other record (`SourceRef`, `crates/verona-model/src/refs.rs`); or
  the string a caller gives each element of a canonical request so lowering
  can map the body back to it, the request source reference
  (`RequestSourceRef`, `crates/verona-provider/src/request.rs`).

## Crate glossaries

A crate with words of its own defines them in `crates/<crate>/GLOSSARY.md`.
Each one links back here and does not redefine a term from this file.
`verona-types` and `verona-syntax` have none: the first's words are
shared vocabulary, defined in this file, and the second's few terms are
defined once, in its module docs.

- [`verona-model`](crates/verona-model/GLOSSARY.md): event forms, reducer,
  path, copy, retention and carry, scope markers, scope status message,
  legal cut, transition operations, approval mode, dispositions,
  measurements.
- [`verona-content`](crates/verona-content/GLOSSARY.md): content block,
  item, provider-bound block, format provider, native payload, opaque
  block, toolset, media source.
- [`verona-store`](crates/verona-store/GLOSSARY.md): journal, head, stored
  event, object, project store, writer lease, catalog facts, projection
  tables, archive, bundle.
- [`verona-provider`](crates/verona-provider/GLOSSARY.md): lowering,
  preparation failure, request source reference, transformation,
  provenance, adapter version, extras key, wire dialect, block index,
  response and request ids, retry attempt, admission, capabilities.
- [`verona-provider-anthropic`](crates/verona-provider-anthropic/GLOSSARY.md):
  Anthropic namespace, model rules, violation and rejection, protocol groups, signed
  thinking, wire types, prompt too long, cache report, count endpoint.
- [`verona-provider-openai`](crates/verona-provider-openai/GLOSSARY.md):
  OpenAI namespace, Responses transport, wire index, stateless reasoning replay,
  Responses rules, rejection.
- [`verona-provider-compat`](crates/verona-provider-compat/GLOSSARY.md):
  provider name, Open Responses, feature, local server, serving window,
  conversation, Responses compaction, Gemini namespace.
- [`verona-provider-cloud`](crates/verona-provider-cloud/GLOSSARY.md):
  deployment selector, Bedrock model id, Vertex publisher, Azure deployment,
  SDK credentials.
- [`verona-catalog`](crates/verona-catalog/GLOSSARY.md): model entry, model
  kind, limits, features, pricing, snapshot, overrides, catalog cache, frozen
  catalog, base model id, model capabilities, data retention, reasoning
  capabilities.
- [`verona-roles`](crates/verona-roles/GLOSSARY.md): role definition, role
  kind, requirements, fallback chain, preference, data policy, provider
  priority, session override, params, effort, resolution, availability and
  model info.
- [`verona-decision`](crates/verona-decision/GLOSSARY.md): decision model,
  decision point, question and state, answer and confidence, decision mode
  and threshold, resolution and escalation, backend, approval evaluation.
- [`verona-credentials`](crates/verona-credentials/GLOSSARY.md): resolution
  chain, key source, credentials section, helper, credential store and
  backend, credential name, native vault, OAuth account, MCP grant target,
  secret environment.
- [`verona-tokens`](crates/verona-tokens/GLOSSARY.md): tokenizer family,
  precision, estimator registry, heuristic, count cache, whole-request count,
  frame, calibration, fit to budget.
- [`verona-prompt`](crates/verona-prompt/GLOSSARY.md): template id and
  reference, template registry and override, system prompt and system
  block, section and family variant, environment facts, notice, mention
  and attachment.
- [`verona-instructions`](crates/verona-instructions/GLOSSARY.md):
  instruction file and scope, project root, load order, import, cap,
  instruction snapshot, provenance header, harness layout, instruction load,
  file gate.
- [`verona-context`](crates/verona-context/GLOSSARY.md): entry cost and path
  account, model limits and input budget, headroom, spill, cache placement,
  deferred tools, tool search and dispatch, archive tools, compaction
  handoff.
- [`verona-tools`](crates/verona-tools/GLOSSARY.md): origin, namespace,
  local name, source trust, definition, hints and concurrency class,
  variant, result and error, tool content and client rendering,
  environment handle, tool timeouts, validation and repair, inline limit.
- [`verona-tools-fs`](crates/verona-tools-fs/GLOSSARY.md): file state
  tracker, read before write, file snapshot, text format, dominant line
  ending, binary, not editable, ignored and excluded, near match,
  structural pattern, file watch.
- [`verona-tools-patch`](crates/verona-tools-patch/GLOSSARY.md): patch,
  hunk, environment ID line, planned path, patch access, change and
  failure, context match, preferred line ending, edit style.
- [`verona-tools-web`](crates/verona-tools-web/GLOSSARY.md): hosted and
  harness web search, registration, search settings, prompted fetch,
  untrusted Markdown.
- [`verona-tools-session`](crates/verona-tools-session/GLOSSARY.md): plan,
  plan approval, question, answer source, question host.
- [`verona-exec`](crates/verona-exec/GLOSSARY.md): backend contract,
  environment id and kind, outside and escaping the roots, invocation,
  command spec, process tree, outcome, head and tail, secret environment,
  login environment, mounted environment, shared environment and confined
  shell.
- [`verona-permissions`](crates/verona-permissions/GLOSSARY.md): effect,
  rule, rule layer, ceiling, mode and decision, tool info, approval,
  suggested and remembered rule, untrusted observations, MCP description
  id, path policy, trust record, Claude rule import.
- [`verona-sandbox`](crates/verona-sandbox/GLOSSARY.md): worker, sandbox,
  binding, network rule, egress, write grant and retry, approval match.
- [`verona-checkpoint`](crates/verona-checkpoint/GLOSSARY.md): file
  checkpoint, checkpoint database, Git object id, tree, file mode, covered,
  skipped and excluded files, workspace evidence, session worktree, Git
  summary.
- [`verona-config`](crates/verona-config/GLOSSARY.md): layer, provenance,
  key path, section, ignore file list, profile, workspace trust, storage
  roots, project identity, project source, path boundary, project root.
- [`verona-mcp`](crates/verona-mcp/GLOSSARY.md): server name, declaration
  and discovery, tool filter, endpoint, source, health and lifecycle,
  catalogue snapshot, description cap and id, deferred tools, resource
  tools, elicitation, legacy callbacks.
- [`verona-skills`](crates/verona-skills/GLOSSARY.md): skill, skill name,
  root and boundary, package root, skill catalog, manual, activation,
  allowed tools, ceiling and permit.
- [`verona-hooks`](crates/verona-hooks/GLOSSARY.md): hook point and event,
  handler and registry, outcome, failure policy, continuation, hook stop
  reason, handler kinds, Claude command event and matcher, errors.
- [`verona-commands`](crates/verona-commands/GLOSSARY.md): slash command,
  command name, native command, tool grants, template reference, agent
  definition, Claude import, MCP prompt.
- [`verona-script`](crates/verona-script/GLOSSARY.md): runtime, step and
  suspension, host call, batch, limits, script snapshot, stubs, stub
  fingerprint, script tools.
- [`verona-lsp`](crates/verona-lsp/GLOSSARY.md): server definition,
  language id, registry, root and instance, authorized file, symbol tool,
  close reason, position, edit diagnostics.
- [`verona-protocol`](crates/verona-protocol/GLOSSARY.md): client event,
  resume point, client command, session control, output index, wire mirror,
  approval shapes, capability, feed, session end, bindings.
- [`verona-log`](crates/verona-log/GLOSSARY.md) defines visibility, strategy,
  policy requests and writer capabilities.
- [`verona-log-macros`](crates/verona-log-macros/GLOSSARY.md) defines
  bindings, slots, modifiers and numeric directives.
- [`verona-telemetry`](crates/verona-telemetry/GLOSSARY.md): content,
  redaction hook, filter source, span and span outcome, operation kind,
  export writer, exporter, trace parent, usage report.
- [`verona-testkit`](crates/verona-testkit/GLOSSARY.md): cassette, record
  and replay, match mode, cassette and golden redactors, scripted provider
  and turn, fixtures and test clock, simulation, borrowed sources.
- [`verona-core`](crates/verona-core/GLOSSARY.md): engine, writer, handle
  and reader, session environment, frontier, run and loop stop, iteration
  and budget, freeze, request kind, transport attempt, batch and barrier,
  steering, scope tools, after-edit check, reconciliation, child session,
  transcript.
- [`verona-cli`](crates/verona-cli/GLOSSARY.md): exit code, run status,
  headless, serve modes, host settings, built-in provider, Chat Completions
  registration, profile, log level.
- [`verona-acp`](crates/verona-acp/GLOSSARY.md): ACP session id, prompt
  turn, stop reason, ACP tool call id, tool kind, permission request,
  position, internal invocation, client MCP servers, command and request
  ids, resource link.

## Types

One row per type that carries a shared concept. #726 reads this table line
by line, so every row keeps this format:

- The table is the first one after this heading: a header row, a separator
  row, then one row per line. It ends at the first line that does not start
  with `|`.
- Each row has six cells, in this order. No cell contains `|`.
  1. **Concept**: plain words.
  2. **Type**: one type name in backticks, without a module path or generic
     parameters. A name that ends in `!` is a macro, and the row stands for
     every type that the macro generates in the **Defined in** file. A
     standard-library type (`String` or `&str`) means the concept has no
     type of its own yet: **Defined in** then names the file of the field or
     parameter that carries it, and no definition check applies.
  3. **Defined in**: one repository-relative file path in backticks.
  4. **Allowed mirrors**: empty, or entries separated by `; `. Each entry is
     a file path in backticks followed by its reason in parentheses, and a
     reason contains no parentheses or semicolons. Each mirror may also
     define a type with this name.
  5. **Text form**: how a value is written as text, by `Display` or serde,
     or empty when it has none.
  6. **Planned change**: empty, or issue numbers separated by `, `: the
     issues that move, merge, rename or retire the type. For a `String` or
     `&str` row, the issues that give the concept its own type or name.
- A type that a macro generates counts as defined in the file that invokes
  the macro. A `string_id!` call spells out `pub struct Name(String);`, but
  `define_id!` takes each id's bare name, so a text search for
  `struct SessionId` finds nothing.
- When a type moves, update **Defined in** and remove obsolete mirrors.
  Reserve **Allowed mirrors** for independent definitions. Omit re-exports
  and staged aliases from that column. Keep the retirement issue in
  **Planned change** while a staged alias remains and remove it when the
  last use moves. Follow the [migration rules](AGENTS.md#types-and-shared-definitions).
- Two rows share a type name only when they are different concepts, as the
  two `ToolDefinition` rows are. Each of their files may define the type.

| Concept | Type | Defined in | Allowed mirrors | Text form | Planned change |
| --- | --- | --- | --- | --- | --- |
| Opt-in contract for logging a value | `Loggable` | `crates/verona-log/src/lib.rs` |  |  |  |
| Reviewed operation name for tracing | `OperationName` | `crates/verona-telemetry/src/span.rs` |  | approved registered spelling or `unknown` |  |
| Late local invocation updates | `InvocationFields` | `crates/verona-telemetry/src/span.rs` |  | in memory only |  |
| Reviewed provider and model pair | `ModelLabels` | `crates/verona-log/src/labels.rs` |  |  |  |
| Provider label for tracing | `ProviderLabel` | `crates/verona-log/src/labels.rs` |  | reviewed spelling or `unknown` |  |
| Model label for tracing | `ModelLabel` | `crates/verona-log/src/labels.rs` |  | reviewed spelling or `unknown` |  |
| Approved numeric logging projection | `Numeric` | `crates/verona-log/src/number.rs` |  |  |  |
| Logging privacy settings | `Context` | `crates/verona-log/src/context.rs` |  |  |  |
| Checked tracing interval | `Span` | `crates/verona-log/src/span.rs` |  |  |  |
| Typed setter for an initially empty span field | `Late` | `crates/verona-log/src/span.rs` |  |  |  |
| Provider registration key | `ProviderId` | `crates/verona-types/src/provider.rs` |  | any string, such as `anthropic` |  |
| Model id, the provider's name for a model | `ModelId` | `crates/verona-types/src/provider.rs` |  | any string, such as `claude-opus-5-5` |  |
| Role name | `RoleId` | `crates/verona-types/src/role.rs` |  | any string, such as `main` |  |
| Configured HTTP endpoint | `HttpEndpoint` | `crates/verona-types/src/endpoint.rs` |  | normalized URL as a string |  |
| Model family for prompt and tool variants | `ModelFamily` | `crates/verona-catalog/src/family.rs` |  | lowercase ASCII letters, digits, `-` and `_`, such as `claude` |  |
| Parts of a model id: prefixes, base id and suffix | `ModelIdParts` | `crates/verona-types/src/model_id.rs` |  |  |  |
| Model line, version and date of a Claude model id | `ClaudeParts` | `crates/verona-types/src/model_id.rs` |  |  |  |
| Adapter id | `AdapterId` | `crates/verona-types/src/provider.rs` |  | any string, such as `anthropic` or `azure.<namespace>.<deployment>` |  |
| Binding namespace of provider-bound content | `BindingNamespace` | `crates/verona-types/src/provider.rs` |  | any string, such as `openai` |  |
| Id of a provider's reasoning item | `ReasoningItemId` | `crates/verona-types/src/provider.rs` |  | any string, such as `rs_1` |  |
| Id of a file in a provider's store | `ProviderFileId` | `crates/verona-types/src/provider.rs` |  | any string, such as `file_1` |  |
| Id a provider gave one request | `ProviderRequestId` | `crates/verona-types/src/provider.rs` |  | any string, such as `req_1` |  |
| Quota scope for rate limits | `QuotaScope` | `crates/verona-provider/src/ratelimit.rs` |  | any string, such as `anthropic/count_tokens` |  |
| Model catalog | `Catalog` | `crates/verona-catalog/src/model.rs` |  |  |  |
| Image and PDF inputs declared for a model | `MediaInputs` | `crates/verona-catalog/src/model.rs` |  |  |  |
| Built-in tool | `BuiltinTool` | `crates/verona-types/src/builtin_tool.rs` |  | exact registered name, such as `read` or `apply_patch` |  |
| Tool name, as a tool gives it | `&str` | `crates/verona-tools/src/tool.rs` |  | ASCII letters, digits, `_` and `-` |  |
| Qualified tool name, as the model calls it | `ToolName` | `crates/verona-types/src/tool_name.rs` |  | `read`, `{namespace}__{name}` or `mcp__{server}__{name}` |  |
| Parsed tool name | `ToolNameParts` | `crates/verona-types/src/tool_name.rs` |  | a built-in, extension, MCP server tool or other spelling |  |
| Extension namespace or MCP server name | `ToolNamespace` | `crates/verona-types/src/tool_name.rs` |  | validated on construction and deserialization |  |
| Built-in file behavior | `FileAccess` | `crates/verona-tools/src/meta.rs` |  |  |  |
| File policy argument | `PathArgument` | `crates/verona-tools/src/meta.rs` |  |  |  |
| Tool definition the registry snapshots at registration | `ToolDefinition` | `crates/verona-tools/src/tool.rs` |  |  |  |
| Static native tool family | `ToolFamily` | `crates/verona-tools/src/tool/native.rs` |  | one frozen tool and its declared signatures |  |
| Bound native mode | `NativeMode` | `crates/verona-tools/src/tool/native.rs` |  | in memory only |  |
| Native tool mode identity | `ModeIdentity` | `crates/verona-tools/src/tool/native.rs` |  | tool label, mode and package revision |  |
| Native result presentation | `NativePresentation` | `crates/verona-core/src/prepare/views.rs` |  | optional `presentation` beside the operation's `native` result |  |
| Selected result renderer | `SelectedView` | `crates/verona-core/src/prepare/views.rs` |  | resource label and revision |  |
| Native view status | `ViewStatus` | `crates/verona-core/src/prepare/views.rs` |  | snake case |  |
| Window selection | `WindowSelection` | `crates/verona-core/src/prepare/views.rs` |  | numbers shown and omitted by the host |  |
| Historical view choice | `ResultView` | `crates/verona-core/src/prepare/views.rs` |  | in memory only |  |
| Newly inspected result | `HistoricalResult` | `crates/verona-core/src/scheduler/spill_reader.rs` |  | in memory only |  |
| Native operation result | `NativeResult` | `crates/verona-tools/src/result/native.rs` |  | optional `native` on a tool result |  |
| Native success contract identity | `SuccessContract` | `crates/verona-tools/src/result/native.rs` |  | label, revision and schema digest |  |
| Checked result retention | `CheckedEvidence` | `crates/verona-tools/src/result/native.rs` |  | tagged by `retention` |  |
| Native execution status | `ExecutionStatus` | `crates/verona-tools/src/result/native.rs` |  | snake case |  |
| Certainty about effects | `EffectCertainty` | `crates/verona-tools/src/result/native.rs` |  | snake case |  |
| Coverage of the source | `SourceCompleteness` | `crates/verona-tools/src/result/native.rs` |  | snake case |  |
| Native evidence limits | `EvidenceLimits` | `crates/verona-context/src/spill/evidence.rs` |  | in memory only |  |
| Bound native structural contract | `NativeSchema` | `crates/verona-tools/src/validate/native.rs` |  | in memory only |  |
| One packaged tool request and reply | `Exchange` | `crates/verona-tools/src/exchange.rs` |  | `json-stdio/v1`, a single document per direction |  |
| Native value being checked | `SchemaBoundary` | `crates/verona-tools/src/validate/native.rs` |  | arguments, parameters, context, success or outcome |  |
| Native schema registration input | `SchemaSource` | `crates/verona-core/src/prepare/schemas.rs` |  | inline document, captured file or typed reference |  |
| Tool declared in a canonical request | `ToolDefinition` | `crates/verona-provider/src/request.rs` |  |  |  |
| Model-facing content block of a tool result | `ToolContent` | `crates/verona-tools/src/result.rs` | `crates/verona-protocol/src/event.rs` (the client protocol's form) | a JSON object tagged by `type`, such as `text`; the protocol form is tagged by `kind` |  |
| One file's change as a unified diff, shown to the client | `FileDiff` | `crates/verona-tools/src/result.rs` | `crates/verona-protocol/src/event.rs` (the client protocol's form) |  |  |
| Line-ending style of a text file | `LineEnding` | `crates/verona-tools-fs/src/text.rs` |  |  |  |
| Line number, counting from 1 | `LineNumber` | `crates/verona-types/src/line.rs` |  | a plain integer, at least 1 |  |
| Inclusive range of line numbers | `LineRange` | `crates/verona-types/src/line.rs` | `crates/verona-protocol/src/command.rs` (the client protocol's form) | an object with `start` and `end`, such as `{"start":2,"end":7}`; an attachment selection writes `#L2-L7` |  |
| Tool call id of a tool the harness runs | `ToolCallId` | `crates/verona-types/src/tool_call.rs` |  | any string: the provider's id, such as `toolu_01A…` |  |
| Tool call id of a tool the provider runs | `ServerToolCallId` | `crates/verona-types/src/tool_call.rs` |  | any string: the provider's id, such as `srvtoolu_01A…` |  |
| Approval request id | `ApprovalId` | `crates/verona-types/src/approval.rs` |  | any string; the engine uses the operation id's text, followed by `/scope-change` for the question about a change to the scope |  |
| The question put to a person about one tool call | `ApprovalRequest` | `crates/verona-permissions/src/approval.rs` |  |  |  |
| Who settled an approval request | `ApprovalSource` | `crates/verona-permissions/src/approval.rs` |  | a JSON object tagged by `kind`, such as `headless` |  |
| An approval a person chose to remember as a rule | `RememberedRule` | `crates/verona-permissions/src/approval.rs` |  |  |  |
| Where a remembered rule is kept | `RememberScope` | `crates/verona-permissions/src/approval.rs` | `crates/verona-protocol/src/command.rs` (the client protocol's form) | `session`, `project`, `shared-project` or `user` |  |
| Permission mode, the baseline for tool calls no rule settles | `PermissionMode` | `crates/verona-types/src/permission.rs` | `crates/verona-protocol/src/command.rs` (the client protocol's form); `crates/verona-cli/src/args.rs` (the CLI flag's form) | `default`, `accept-edits`, `plan` or `bypass` |  |
| Generated command id in the event envelope | `CommandId` | `crates/verona-model/src/id.rs` |  | `cmd_` followed by 32 lowercase hex digits |  |
| Client-chosen command id | `ClientCommandId` | `crates/verona-protocol/src/command.rs` |  | any string |  |
| Generated ids that spec section 2 names, one per prefix in the `verona_model::id` module docs | `define_id!` | `crates/verona-model/src/id.rs` |  | the type's prefix and `_`, followed by 32 lowercase hex digits |  |
| Session sequence number | `Seq` | `crates/verona-model/src/id.rs` |  | a decimal number; a session's first event is 1 |  |
| Scope text origins in a replay | `ScopeTextOrigins` | `crates/verona-core/src/api.rs` |  | in memory only |  |
| Project id, which names the data directory | `ProjectId` | `crates/verona-types/src/project.rs` |  | `<name>-<16 hex digits>`, or the 16 digits alone; a recorded one can be any string |  |
| Project key, which names the personal settings file and the trust record | `ProjectKey` | `crates/verona-config/src/paths.rs` |  | `<name>-<16 hex digits>`, or the 16 digits alone |  |
| Why a Git inspection failed, by step | `InspectError` | `crates/verona-checkpoint/src/git.rs` |  | in memory only |  |
| A project's data paths | `ProjectDataPaths` | `crates/verona-config/src/paths.rs` |  |  |  |
| Advisory lock held on an open file | `FileLock` | `crates/verona-config/src/lock.rs` |  |  |  |
| Path with its links followed, of something that was there | `CanonicalPath` | `crates/verona-config/src/canonical.rs` |  | in memory only |  |
| Directory that a discovered file must stay inside | `PathBoundary` | `crates/verona-config/src/boundary.rs` |  | in memory only |  |
| Host read check on a discovered definition | `DiscoveryGate` | `crates/verona-config/src/boundary.rs` |  | in memory only |  |
| Project catalog of sessions | `Catalog` | `crates/verona-store/src/catalog.rs` |  |  |  |
| Name of an ignore file that the settings list | `IgnoreFileName` | `crates/verona-types/src/ignore_file.rs` |  | 1 to 64 ASCII letters, digits, `.`, `_` and `-`, except `.` and `..`, such as `.veronaignore` |  |
| Patterns in one ignore file | `IgnorePatterns` | `crates/verona-config/src/ignore_patterns.rs` |  | in memory only |  |
| Way to read the lines of an ignore file, as the `ignore` crate or as Git | `Reading` | `crates/verona-config/src/ignore_patterns.rs` |  | in memory only |  |
| Configuration key path | `KeyPath` | `crates/verona-config/src/layer.rs` |  | a TOML dotted key, such as `roles."my role".model` |  |
| Workspace roots | `Roots` | `crates/verona-exec/src/env.rs` |  |  |  |
| Host binding for a frozen executable | `PackagedTool` | `crates/verona-core/src/scheduler/packaged.rs` |  | in memory only |  |
| Private executable and empty working directory | `StagedHelper` | `crates/verona-exec/src/env/package.rs` |  | in memory only |  |
| Protocol stream limits and deadline | `PipeLimits` | `crates/verona-exec/src/process/piped.rs` |  | in memory only |  |
| Complete, separate protocol streams and exit status | `PipeOutput` | `crates/verona-exec/src/process/piped.rs` |  | in memory only |  |
| A protocol launch, transfer or cleanup failure | `PipeError` | `crates/verona-exec/src/process/piped.rs` |  | in memory only |  |
| Path resolved inside the workspace roots | `ResolvedPath` | `crates/verona-exec/src/env.rs` |  | in memory only |  |
| Physical path that an environment reports | `PhysicalPath` | `crates/verona-exec/src/env.rs` |  | in memory only |  |
| Id of a Git object | `GitOid` | `crates/verona-checkpoint/src/oid.rs` |  | 40 or 64 lowercase hex digits |  |
| Captured workspace state | `WorkspaceRef` | `crates/verona-model/src/workspace.rs` |  |  |  |
| Path that the permission policy allowed | `CheckedPath` | `crates/verona-permissions/src/paths.rs` |  |  |  |
| Filter for the paths the model may see | `PathVisibility` | `crates/verona-tools-fs/src/visibility.rs` |  |  |  |
| Walk over the symbolic links in a path | `LinkWalk` | `crates/verona-types/src/links.rs` |  |  |  |
| One path that resolving a path passes through | `Hop` | `crates/verona-types/src/links.rs` |  |  |  |
| Absolute path, as it was written | `AbsolutePath` | `crates/verona-types/src/path.rs` |  | the path itself |  |
| Working directory that a session's journal holds | `RecordedWorkingDirectory` | `crates/verona-model/src/session.rs` |  | the path itself, or any text from an old session |  |
| Config root, the directory that project settings are read from | `ConfigRoot` | `crates/verona-types/src/path.rs` |  | in memory only |  |
| Lexically normalized path | `NormalizedPath` | `crates/verona-types/src/path.rs` |  |  |  |
| Markdown file split into YAML front matter and body | `FrontMatter` | `crates/verona-types/src/front_matter.rs` |  |  |  |
| BLAKE3 digest of a stored object, cached input, file state or complete attachment source | `Blake3Digest` | `crates/verona-types/src/digest.rs` |  | 64 lowercase hex digits, optionally prefixed with `blake3:` by name |  |
| Private login capture for a session and working directory | `LoginCaptureDigest` | `crates/verona-exec/src/login.rs` |  | 64 lowercase hex digits |  |
| Checkpoint key for one offline decision experiment | `JobId` | `crates/verona-decision/src/eval/run.rs` |  | 64 lowercase hex digits |  |
| Object reference | `ObjectRef` | `crates/verona-model/src/id.rs` |  | `blake3:` followed by 64 lowercase hex digits |  |
| Template registry id | `TemplateId` | `crates/verona-prompt/src/template.rs` |  | a relative slash path with no backslashes or empty, `.` or `..` segments, such as `system/base.md` |  |
| Template source digest | `TemplateDigest` | `crates/verona-prompt/src/template.rs` |  | `blake3:` followed by 64 lowercase hex digits |  |
| Auxiliary preamble digest for token calibration | `PreambleDigest` | `crates/verona-tokens/src/endpoint.rs` |  | `blake3:` followed by 64 lowercase hex digits |  |
| Spill handle | `SpillHandle` | `crates/verona-types/src/digest.rs` |  | `spill:` followed by 64 lowercase hex digits |  |
| Fingerprint of an MCP tool description, which a remembered MCP approval names | `McpDescriptionId` | `crates/verona-types/src/fingerprint.rs` |  | 64 lowercase hex digits |  |
| Search endpoint digest | `SearchEndpointDigest` | `crates/verona-tools-web/src/search.rs` |  | array of 32 bytes |  |
| Script stub fingerprint | `StubFingerprint` | `crates/verona-script/src/stubs.rs` |  | 64 lowercase hex digits in the epoch source |  |
| Wall-clock instant | `Timestamp` | `crates/verona-types/src/time.rs` |  | a number: milliseconds since the Unix epoch, UTC |  |
| Injectable clock | `Clock` | `crates/verona-types/src/time.rs` |  |  |  |
| An error with its causes, as text | `ErrorChain` | `crates/verona-types/src/error.rs` |  | the error's message and each source's, joined by `: ` |  |
| A dependency's error that can repeat its causes in its message | `ForeignError` | `crates/verona-types/src/error.rs` |  | the dependency's message |  |
| Text that is safe to print | `Escaped` | `crates/verona-types/src/escape.rs` |  | the text, with each control character, line separator and direction override as `\n`, `\t`, `\r` or `\uXXXX` |  |
| Provider key or bearer token | `Secret` | `crates/verona-types/src/secret.rs` |  | no `Display` or `Serialize` |  |
| Host key for Monty snapshots | `SnapshotKey` | `crates/verona-script/src/monty/snapshot.rs` |  | no `Display` or `Serialize` |  |
| Secret matching in text and bytes | `Scrubber` | `crates/verona-types/src/secret/scrubber.rs` |  |  |  |
| Secret matching across byte chunks | `StreamScrubber` | `crates/verona-types/src/secret/scrubber.rs` |  |  |  |
| Name of an environment variable | `EnvVarName` | `crates/verona-types/src/env_var.rs` |  | not empty, with no `=` and no NUL, such as `PATH` |  |
| Credential header scheme | `CredentialHeader` | `crates/verona-provider/src/http.rs` |  |  |  |
| Name a stored credential or OAuth grant is filed under | `CredentialName` | `crates/verona-credentials/src/keychain.rs` |  | 1 to 120 ASCII letters, digits, `.`, `_` or `-`, starting with a letter or digit, such as `openai` |  |
| Hook handler name | `HandlerName` | `crates/verona-hooks/src/handler.rs` |  | any nonblank string, preserved exactly and unique per hook point |  |
| Logical resource root | `ResourceRoot` | `crates/verona-types/src/resource.rs` |  | a name such as `builtin` |  |
| Logical package path | `PackagePath` | `crates/verona-types/src/resource.rs` |  | slash-separated names |  |
| Package under a named root | `ResourcePackage` | `crates/verona-types/src/resource.rs` |  | `@root//package` |  |
| Native target or alias name | `ResourceName` | `crates/verona-types/src/resource.rs` |  | `[a-z][a-z0-9_-]*` |  |
| Absolute resource label | `ResourceLabel` | `crates/verona-types/src/resource.rs` |  | `@root//package:name` |  |
| Resolved manual request | `ManualSelection` | `crates/verona-types/src/resource.rs` |  | Absolute label and optional static section key |  |
| Declared resource reference | `ResourceRef` | `crates/verona-types/src/resource.rs` |  | absolute label, `//package:name` or `:name` |  |
| Declared resource kind | `ResourceKind` | `crates/verona-types/src/resource.rs` |  | `tool`, `manual`, `command`, `schema` or `view` |  |
| Alias in a resource namespace | `ResourceAlias` | `crates/verona-config/src/resources.rs` |  | kind and name |  |
| Package-relative filename | `PackageFile` | `crates/verona-config/src/packages.rs` |  | plain slash-separated components, such as `sections/windows.md` |  |
| Native source decision | `PackageProvenance` | `crates/verona-config/src/packages.rs` |  | boundary, origin and candidate selection |  |
| Selected native tool implementation | `PackageImplementation` | `crates/verona-core/src/prepare/packages/snapshot.rs` |  | built-in build or selected executable and runtime |  |
| Package registration pinned for an invocation | `FrozenPackages` | `crates/verona-core/src/prepare/packages/snapshot.rs` |  | package index in the epoch preamble and referenced objects |  |
| Captured package declarations and files | `PackageInventory` | `crates/verona-config/src/packages.rs` |  | in memory only |  |
| Native resource lookup in one scope | `ResourceBindings` | `crates/verona-config/src/resources.rs` |  | in memory only |  |
| Skill name | `SkillName` | `crates/verona-skills/src/skill.rs` |  | normalized to NFKC; 1 to 64 lowercase letters, digits and single inner hyphens, such as `review-notes` |  |
| Slash command name, without the leading slash | `CommandName` | `crates/verona-commands/src/command.rs` |  | not empty, with no `/`, `\`, whitespace or control characters, such as `review` or `maintenance:describe` |  |
| Name that selects a child agent profile | `AgentName` | `crates/verona-commands/src/agent.rs` |  | not empty, with no `/`, `\`, whitespace or control characters, such as `auditor` |  |
| Material captured for a decision backend | `Context` | `crates/verona-core/src/decisions/context.rs` |  |  |  |
| Decision point key | `DecisionPointKey` | `crates/verona-decision/src/mode.rs` |  | not empty, with no whitespace, such as `stop_check` |  |
| Cutoff that a probability or a confidence has to reach | `Threshold` | `crates/verona-decision/src/mode.rs` |  | a number from 0 to 1 |  |
| Probability and confidence cutoffs of an offline approval policy | `Cutoffs` | `crates/verona-decision/src/eval/policy.rs` |  | a two-element array, `[probability, confidence]` |  |
| Media type | `MediaType` | `crates/verona-types/src/media_type.rs` |  | `type/subtype` with optional parameters, kept as given; a recorded field also reads text that does not validate, which matches no type |  |
| Count of bytes, for a size or a limit | `ByteSize` | `crates/verona-types/src/byte_size.rs` |  | bare integer count of bytes, exact `Display` such as `32 KiB` or `1500 bytes` |  |
| Duration in milliseconds, within bounds | `Millis` | `crates/verona-types/src/duration.rs` |  | a bare whole number of milliseconds, such as `4000` |  |
| Configured duration in seconds, within bounds | `Secs` | `crates/verona-types/src/duration.rs` |  | a bare whole number of seconds, such as `5` |  |
| Offline and calibrated input token estimates | `InputEstimate` | `crates/verona-tokens/src/endpoint.rs` |  |  |  |
| Baseline token count, from an offline estimator before calibration | `BaselineTokens` | `crates/verona-types/src/tokens.rs` |  | a decimal number |  |
| Billed token count, in the provider's units: usage, bills and limits | `BilledTokens` | `crates/verona-types/src/tokens.rs` |  | a decimal number |  |
| Billed token counts for one response | `Usage` | `crates/verona-provider/src/event.rs` | `crates/verona-protocol/src/event.rs` (the client protocol's form); `crates/verona-provider-anthropic/src/wire.rs` (the Anthropic API's wire form) |  |  |
| Index of a content block in one streamed response, and its position in the finished output, in provider events and client events alike | `BlockIndex` | `crates/verona-types/src/index.rs` |  | a plain integer from 0, at most `u32::MAX` |  |
| Index of a summary part in a reasoning block | `SummaryPartIndex` | `crates/verona-types/src/index.rs` |  | a plain integer from 0, at most `u32::MAX` |  |
| An amount of US dollars, finite and not negative | `Usd` | `crates/verona-types/src/money.rs` |  | a bare number, such as `0.75` |  |
| A price in US dollars per million tokens, finite and not negative | `UsdPerMTok` | `crates/verona-types/src/money.rs` |  | a bare number, such as `3.0` |  |
| Whole millionths of a US dollar, the unit of cost budgets | `MicroUsd` | `crates/verona-types/src/money.rs` |  | a bare integer, such as `500000` |  |
| Reasoning effort level, in role preferences and canonical requests | `ReasoningEffort` | `crates/verona-types/src/effort.rs` |  | `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max` |  |
| Reasoning effort level as the client protocol gives it, a mirror of `ReasoningEffort` that converts with `From` | `Effort` | `crates/verona-protocol/src/command.rs` | `crates/verona-provider-anthropic/src/wire.rs` (the Anthropic API's wire form, `low` to `max`) | `none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max` |  |
| What a model is used for: a catalog model's kind and the kind of model a role needs | `ModelKind` | `crates/verona-catalog/src/model.rs` |  | `llm` or `decision` |  |
| Observed change to a workspace file the model has read, which a notice reports | `FileChange` | `crates/verona-tools-fs/src/watch.rs` |  | `created`, `modified` or `removed` |  |
| Typed reference to the record something came from | `SourceRef` | `crates/verona-model/src/refs.rs` |  | a JSON object whose `type` names the kind, such as `entry` |  |
| Source of one element of a canonical request | `RequestSourceRef` | `crates/verona-provider/src/request.rs` |  | `preamble:` and a `PreambleSource`, such as `preamble:system:0`, or a context entry id |  |
| Why a model stopped one response | `StopReason` | `crates/verona-provider/src/event.rs` | `crates/verona-protocol/src/event.rs` (the client protocol's form); `crates/verona-provider-anthropic/src/wire.rs` (the Anthropic API's wire form) | snake_case variant names, such as `end_turn` or `stop_sequence` |  |
| How an ACP prompt turn ended, a different concept with the same type name | `StopReason` | `crates/verona-acp/src/lib.rs` |  | `end_turn`, `cancelled`, `max_turn_requests`, `max_tokens` or `refusal` |  |

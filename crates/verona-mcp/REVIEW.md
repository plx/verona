# Review notes: verona-mcp

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-mcp`.

- A server starts only from a host-approved declaration (`Servers::discover`,
  `src/config.rs`): the host's Claude state file, the project's `.mcp.json`
  only when `config.workspace_trusted()`, and the execution settings.
  `validate_namespace` runs before any launch. Manifest parsing and the
  enablement rule (`enabled = false` or `disabled = true`; any other type is an
  error) live only here. `Servers::inspect` uses the same import precedence,
  native overrides and validation as discovery. A candidate awaiting checkout
  approval can appear in diagnostics but cannot hide an approved declaration.
  `Inspection::pending_errors` has the error that discovery would give for an
  approved declaration once the checkout is approved, unless the declaration
  has that error already. Inspection gets it from the same merge as discovery,
  never from the checkout's fields alone (#1517).
- Settings with only flags or filters never start a server and never stop a
  session because their server is missing (#1512). Their values are still
  checked. Code that adds servers from another source applies the user's
  entry of that name or refuses the server, as `client_mcp_environment`
  (`crates/verona-cli/src/serve/acp.rs`) does, because the filter can be what
  keeps a tool away from the model.
- An error about a declaration is an `InvalidServer`, which `discover` and
  `inspect` share. It names the key and the file, and the line of a native
  setting, never a value: `manifest` and `server` replace serde's message,
  because `env` values can be secrets. A new `ServerError` gives its field in
  `ServerError::field`, or the error names only the server (#1472). A name
  that `validate_namespace` has not checked is shown through `Escaped::line`
  (#1262).
- A transport error shows only the scheme, host and port of a server's URL,
  because the path and the query can hold a token. `Client`
  (`src/connection/client.rs`) wraps both HTTP clients and rewrites an error
  before `rmcp` logs or returns it. It also drops the body of an HTTP failure
  and the `WWW-Authenticate` header, which often repeat the path. After an
  update of `rmcp` or `reqwest`, check their new error variants there. The
  reason why Verona has no OAuth token goes into an `Auth` error (`refused`,
  `src/authorization.rs`), because `Client` takes an owned
  `UnexpectedServerResponse` for the body of a response (#791). The
  message of a JSON-RPC error is the server's own text and stays.
  `ServersError` (`src/config.rs`) holds it as `Escaped`, because a command
  prints that error (#1404).
- The OAuth client of `rmcp` logs the whole URL, so every call to it runs
  under `Span::silent` (`src/authorization.rs`). Registration, sign-in and
  refresh use `verona-credentials` instead, which logs nothing.
  `the_log_of_an_oauth_server_leaves_out_its_path_and_query`
  (`tests/oauth_log.rs`) reads the log of all of them.
- [Declaration parsing](src/config.rs) takes each `env` key as an
  `EnvVarName` and refuses a value with a NUL byte, before launching a process
  (`an_invalid_variable_rejects_the_declaration_without_quoting_it`).
- A stdio server runs without a shell, and `SecretEnvironment::scrub` runs
  after the declaration's `env` is applied, so a declaration cannot put back a
  scrubbed name. The scrub goes by exact name, so a key such as
  `ANTHROPIC_API_KEY=x` must never reach it. Dropping or shutting down
  a stdio source kills the server's process group, so a background job the
  server started stops with it
  (`dropping_a_stdio_source_kills_the_servers_process_tree` and
  `shutting_down_a_stdio_source_kills_the_servers_process_tree`,
  `tests/source.rs`).
- The Streamable HTTP client (`http_client`, `src/connection.rs`) follows no
  redirects and has the shared connect timeout but no total timeout, since SSE
  responses stay open; the source timeout or the tool's execution deadline
  bounds each request. A bearer token goes only to the approved URL
  (`AuthorizedEndpoint::send` refuses another URI; `validate_resource` checks
  origin and path), and a request is resent only after an HTTP authentication
  rejection, since any other failure may follow a call the server already ran.
  OAuth store calls run in `spawn_blocking`.
- A tool call is never replayed on a new connection (crate docs in
  `src/lib.rs`), and cancelling a call drops its future.
- Server text is untrusted. Every tool description starts with `NOTICE` and
  is cut to `MAX_DESCRIPTION_BYTES` on a UTF-8 boundary, a longer nested
  schema description is refused (`src/catalog.rs`), and sources mount as
  `SourceTrust::Untrusted`. Roots and sampling come only from the host
  through `connect_legacy` (`src/legacy.rs`).
- `mcp_description_id` is BLAKE3 over the serde_json encoding of the
  original description and both schemas (`definition`). A change to that
  input or encoding changes every id, so every remembered MCP approval asks
  again. `Snapshot` is the stored object of a `snapshot.recorded` event
  under `mcp:<server>`; its camelCase JSON stays readable.
- A value from a server that other crates rely on is checked where it enters.
  `tool_result` checks an image's `mime_type` with `MediaType::new` and
  replaces an image whose type does not validate, such as `png`, with a text
  notice that names the type and omits the data.

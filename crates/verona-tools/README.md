# Tool sources

Hosts can attach an implementation of `ToolSource` to the session's `ToolRegistry`. A fixed registry of built-in tools already implements this interface. For a remote source, return its current local definitions from `list` and send calls to its `call` method with the supplied operation context. The host assigns the source's namespace and trust.

Attach a source with `attach_source`. For example, the MCP server `code` and the extension `editor` can each list `search`. Their model-visible names are `mcp__code__search` and `editor__search`. The registry passes the local name `search` to each implementation. Use `SourceTrust::Untrusted` for sources whose read-only or concurrency hints the host cannot verify. Such tools receive conservative behavior hints and use an external namespace.

A dynamic source returns a Tokio watch receiver from `subscribe` and sends a notification when its catalogue changes. At a session boundary that permits tool updates, call `refresh_source`. Verona lists once for pending changes and atomically replaces that source's entries. Invalid lists leave the previous catalogue available and can be retried. A closed watch channel removes the source. The host can also call `detach_source` explicitly. Previously captured definition lists and registry snapshots retain their original ordering and content.

## One call to a packaged helper

The [`json-stdio/v1` codec](src/exchange.rs) takes a host operation id,
the selected mode, its checked input and success schemas, its optional
manual label and the final authorized arguments. A `RequestError` rejects
the call before launch. Only the `arguments` object comes from the proposal.

Write `Exchange::request()` to stdin and close it. A helper might read

```json
{"version":1,"call":"opn_00000000000000000000000000000007","mode":"default","arguments":{"items":["a","b"]}}
```

Exit zero after writing one response to stdout. Echo the exact `call`.
A success always includes `value`, even for a declared nullable result.
A string is a complete result when the schema accepts it.

```json
{"version":1,"call":"opn_00000000000000000000000000000007","status":"ok","value":"a, b"}
```

For a domain failure, return `error` in place of `value`.

```json
{"version":1,"call":"opn_00000000000000000000000000000007","status":"error","error":{"code":"empty","argument":"/items","message":"Supply at least one item."}}
```

Use a lowercase name for `code` matching `[a-z][a-z0-9_-]*` up to
64 bytes. Give a nonblank `message` up to 4096 UTF-8 bytes. Of the
control characters, only newline and tab are accepted. The optional
`argument` is an [RFC 6901 pointer](https://www.rfc-editor.org/rfc/rfc6901)
to a supplied value. The optional `manual` must match the mode's bound
absolute manual label exactly. Both references are limited to 1024 bytes.
Neither gives the helper or the caller access to any file.

Allow one UTF-8 JSON document per direction, including up to 1 MiB
total for its envelope, payload and surrounding JSON whitespace. Reject
extra fields, duplicate names, banners and additional documents. Drain
stderr separately. Give `Exchange::finish` the exit status and complete
stdout only. A failed exit overrides a response. Validate a success
before using it and treat all returned content as untrusted. Even if the
helper reports an error or sends nothing, it may already have made changes.

## Static native tools

A host can register several signatures for one implementation. The following
declaration gives `reader` a default call and a separately loadable
`reader.matches` call. The package lists `args.json` and `matches.json` as
assets and exports a result schema named `windows`.

```yaml
name: reader
description: Read a file. Use reader.matches to find literal matches.
input_schemas:
  default: args.json
  matches: matches.json
output_schemas:
  default: {type: string}
  windows: ":windows"
modes:
  default: {input: default, output: default}
  matches: {input: matches, output: windows, exposure: deferred}
```

1. Capture the package and select an implementation in
   [`FrozenPackages`](../verona-core/src/prepare/packages/snapshot.rs).
   The host chooses a scope alias and origin. An extension named `notes`
   would expose `notes__reader` and `notes__reader.matches`. An extension
   always receives conservative permissions and scheduling hints.
2. Call [`FrozenPackages::register_tool`](../verona-core/src/prepare/tools.rs)
   with a `ToolBinding`, a schema cache, the registry and one host
   implementation of `NativeTool`. Registration resolves all inputs,
   successes, optional manuals and views before publishing the family.
   The default must select both default schemas. Named modes can share
   contracts. An error leaves the registry unchanged.
3. Assemble the preamble, pin the same package inventory with
   `pin_packages` and call `with_native_mode` for each bound signature.
   Deferred modes require a separate load. A host can defer additional
   signatures. Registration grants no permission to run a call.
4. Read the chosen mode from the immutable `NativeMode` passed to
   `NativeTool::call`. Two simultaneous calls can use the same input
   with different modes. Each has its own checked contract.

Use `FamilyDefault::Register` for a new family. To add a named mode to
an existing built-in, `FamilyDefault::KeepBuiltin` preserves the original
call, description and result handling. Its input must match the default
schema exactly. Every added mode inherits the existing file policy.

Only the static binder generates dotted mode names. An ordinary
`ToolSource` cannot declare them or re-export the binding. A script
stub cannot select a native mode. Use `RegisteredTool::native_mode` to
inspect the binding independently of provider spelling or model variant.

## Enable the bundled matching reader

The [reader package](../verona-tools-fs/resources/read/package.yaml) is
an opt-in example for hosts. Register the same `Arc<ReadTool>` first as
the existing built-in and then as the implementation for the captured
`@builtin//read:tool`. Select `FamilyDefault::KeepBuiltin`. The package
pins the standard default input for compatibility. A host with a custom
line limit supplies its own matching copy of `ReadTool::input_schema()`.
The preserved reader keeps its original text, image and document handling.

Bind the `plain` and `xml` views to the same `:records` schema. The
[registry fixture](../verona-core/tests/engine_api/reader.rs) shows
how to bind the package and compare both views of one value. The
[matching inputs](../verona-tools-fs/resources/read/matches.json) are
deferred. A literal manual section called `windows` explains the result.

A selection retains the original line endings and reports the digest of
the entire capture. `scan_complete` requires a whole scan and stable
metadata. The reader compares size and modification time around the
capture. A concurrent edit that preserves those fields can escape this
check. Edits still compare the content digest. An omitted window in a
view leaves the recorded evidence and coverage unchanged.

## Returning a native result

Return a successful value with `ToolResult::new(vec![]).with_structured(value)`.
The registry checks it against the chosen output schema. A returned string
keeps its decoded newlines. Rendered text cannot satisfy a missing or
invalid output. For example, the string `"42"` fails an integer schema.

Use `with_execution` to report what the implementation observed about status
and effects. A failure after launch can leave external changes. Use
`with_source` for the captured source version and scan completeness,
independent of the size of the result. A tool cannot issue its own receipt.

The host keeps the checked value with the operation. By default, encoded
JSON up to 32 KiB stays inline. Larger values up to 1 MiB go to the project
object store. The host can set both limits in `SchedulerConfig::evidence`.
A retention limit, a credential match or an unavailable store leaves the
status intact and records why no complete value is available. Model text
has its own byte and token limits. Neither a short display nor missing
evidence grants permission to run the operation again.

## Presenting and inspecting evidence

A mode can name a checked template with `view: ":plain"`. Declare `plain`
as a view resource, bind it to the mode's success schema with
`CheckedTemplate::bind` and pass the same captured view map to
`ToolBinding::views` and `SchedulerConfig::views`. A template such as
`{{ result.report }}` returns that field as text. A template can use
`invocation.tool` and `invocation.mode` in addition to the checked value.

The host reserves space for its scan and selection counts. For a result
with a `windows` array it supplies only a prefix of complete records.
The full result must satisfy the success schema, including `minItems`.
A separate display contract permits fewer windows and preserves each
window's schema and the upper bound on the array.
`presentation.shown_windows` and `presentation.omitted_windows` count
those records independently of how much of the source the tool scanned.
The host charges each selected record's compact JSON before rendering
once and checks the finished text against both display limits. Mock XML,
including closing tags inside source text, remains plain tool output.

An unavailable, failed or oversized view leaves the checked value in place
and shows a short diagnostic within the allowed space. The operation
receipt records the selected renderer, its revision, limits, counts and
rendering outcome. The original model request keeps the delivered bytes.

To inspect the value later, use `SessionReader::inspect_result` with the
operation id, a `ResultView`, current scheduler policy and a host decision
about access for that session and operation. A compatible revised template
can display the same value. A refusal, missing object or incompatible
contract stops inspection. The reader never calls the tool or rereads
the source. Use `SessionReader::invocation_at` for the original request.
Async callers use `SessionReader::offload` for both reads.

## Connecting an MCP server

Use `verona_mcp::McpSource::connect(endpoint, lifecycle, timeout)` to connect an approved server. For a local process, `Endpoint::Stdio` takes a program, its argument vector, a working directory and the host's credential environment policy. For a Streamable HTTP server with anonymous access, pass the server URL to `Endpoint::Http`. The timeout covers the handshake and initial notification subscription.

Choose `Lifecycle::Initialize` for a stateful 2025 server or `Lifecycle::Discover` for a stateless 2026-07-28 server. `Lifecycle::Auto` negotiates with either. Wrap the connected source in an `Arc` and pass a clone to `registry.attach_source(ToolOrigin::mcp("code".parse()?), SourceTrust::Untrusted, source.clone()).await`. Use `Trusted` only when the host can rely on the server's advertised behavior. The registry uses these hints for permissions and scheduling.

Keep the source handle to query `health().await`, request a fresh connection with `restart().await`, or close it with `shutdown().await`. A failed call reports its error. A later call or listing can reconnect, and catalogue change notifications continue across that restart. Cancelling a tool's operation context cancels its outstanding MCP request.

### Remote servers with OAuth

Approve the remote endpoint, its canonical resource URI and its OAuth issuer in the host. Create a `verona_credentials::oauth::mcp::Target` from the issuer and resource. Pass the endpoint URL, target and optional Bearer challenge to `verona_mcp::authorization::discover` to obtain verified server metadata and initial scopes. The OAuth client that `discover` uses writes nothing to the log, because its messages repeat the URL, which can hold a token.

Publish the host's HTTPS client ID metadata document and construct `ClientMetadata` with its URL and the host's name. Create a `TokenStore` from the Verona home's `CredentialStore`. The store keeps grants in the native OS keychain under their issuer and resource. Hosts can reuse a grant after reconnecting, and the store refreshes an expiring grant when the issuer provides a refresh token.

Pass the URL, target, discovered metadata, client metadata, store, scopes and a browser presenter to `AuthorizedEndpoint::new`. Wrap the result in `Endpoint::AuthorizedHttp` and pass it to `McpSource::connect`. The presenter receives a sign-in URL on a blocking worker and can open it in a browser or display it to the user. A noninteractive presenter can return `Err(OAuthError::Presentation)`. A valid stored grant can still authorize the connection. When the server requires a new login or additional scopes, Verona invokes the presenter and can retry the rejected request once. If the sign-in fails or the stored grant cannot be used, the error gives the reason, without a URL, a path or an answer of the issuer.

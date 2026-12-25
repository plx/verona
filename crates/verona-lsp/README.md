# Language-server client

`verona_lsp::client::Client` starts a host-configured language server over stdio. Supply its command, built with `verona_exec::process::long_lived_command`, and its workspace folders, settings and request deadline. The server runs in its own process group, and dropping the client kills the group, including any process the server started. The client answers server configuration, workspace-folder and work-progress requests while other requests are pending. Headless sessions decline server-initiated workspace edits.

Use `open`, `replace` and `close` to synchronize a document. Full-sync servers receive the full text. Incremental servers receive a range covering the previous text in UTF-16 positions. A document is known by the file that its URI names, not by the text of the URI, because servers differ in which characters they encode. A server may also leave characters as they are that a URI does not allow, such as a space, `é` or `[`. The client encodes them before it reads the message, in the fields that hold a URI. Typed requests use `verona_lsp::protocol`. Dropping a pending request future or reaching its deadline sends a cancellation for that request’s ID. Graceful shutdown sends the protocol’s shutdown request and exit notification and waits for the process.

When the connection ends, pending requests and later calls that need it return `ClientError::Closed`. Its source is a `CloseReason`, the first failure that ended the connection. It tells apart a server that closed its output, one that broke the protocol, and a pipe that could not be read or written. A server that exits closes its output, but a write to it can fail first.

A message that is JSON but does not decode costs only that message, and the connection stays open. If it answers a request, that request fails with the cause. If it is a request of the server, the server gets an error as its answer. If it holds the diagnostics of a document, `wait_for_diagnostics` fails for that document with `ClientError::Diagnostics` until the server publishes for it again. If the URI of the diagnostics does not decode, nobody can tell which document they are for, so the client goes on waiting. Verona logs one warning for each lost request or notification, `ignored a language server's message that does not decode`. Its `kind` field is `Diagnostics`, `Progress`, `Request` or `Notification`. The warning leaves out the URI and the rest of the message. The connection still closes if a message is not JSON-RPC 2.0 or a reply has no usable ID, because nobody can tell which request that was for.

`wait_for_idle` waits for reported work tokens to finish and for a quiet interval. `wait_for_diagnostics` also waits for a diagnostic publication for the document, including an empty result after a successful repair. Both have a deadline. Servers determine when they announce indexing and publish diagnostics.

The independent stdio fixture runs with the normal test suite. With `clangd` on PATH, run the real-server check locally using the same command as CI.

```sh
cargo test -p verona-lsp --locked --test client -- --ignored
```

## Registry and lifecycle

The registry recognizes Rust files through rust-analyzer and C-family files through clangd. A host configuration can add a server or replace a built-in definition by name. Each extension belongs to one language ID and server. Commands and arguments are passed directly to the executable.

```toml
[lsp.servers.python]
command = "pyright-langserver"
args = ["--stdio"]
languages = { python = ["py", "pyi"] }
```

An optional `settings` table holds the values the server asks for in its configuration requests. When a setting in `[lsp]` has the wrong type, or its key is unknown or missing, the error names the key, where it was set and what is wrong. It leaves out the rejected value and the text of a `-c` argument, because `settings` and `args` can hold a token.

Construct a `Registry` from the layered Verona config and pass it with the workspace directories to `Manager::new`. The first document or client lookup starts the server under the closest containing root. Files in that root using the same server share its process. After a disconnect the next lookup kills what is left of the old server's process group, starts a fresh process, repeats initialization, and reopens the current in-memory text of each open document. Closed buffers stay closed. An interrupted request returns its error to the caller.

Executables are located by absolute path or by name in the absolute directories of the search path the host passes to `Registry::with_search_path`, normally its `PATH`. The crate does not read `PATH` itself, so a registry with no search path finds only absolute commands. Project and checkout-local server commands require an explicit trust decision for that checkout. If a binary is missing, a host can provide an `install` array of program and arguments and explicitly enable `with_installation(true)` on its manager. The installer runs without a terminal, with its output discarded, and the manager's timeout stops it together with every process it started. A successful installer must leave the configured binary discoverable. Ordinary lookups use preinstalled binaries by default.

## Symbol queries

Set `lsp.tools = true` in your user settings or pass `-c lsp.tools=true` when starting Verona. The default is off. Only host settings can enable this tool. The registry still requires checkout trust before it will use a project-provided language server. Choose servers you trust to run against the workspace. They can read files to build their own indexes.

Ask Verona to find references to a symbol by name. For example, the model can send this request to `lsp`.

```json
{"operation":"references","path":"src/main.c","symbol":"greet"}
```

Every request names a local file so Verona can select the workspace, language and server. Supported operations depend on the server.

| Operation | Arguments in addition to `path` | Result |
| --- | --- | --- |
| `definition`, `references` | `symbol` | Definition or reference locations, including declarations for references |
| `hover` | `symbol` | Type or documentation text |
| `document_symbols` | None | Outline of the named document |
| `workspace_symbols` | `symbol` | Workspace search matches for the query |
| `incoming_calls`, `outgoing_calls` | `symbol` | Callers or callees with call sites |
| `rename` | `symbol`, `new_name` | Proposed text changes across readable files |
| `code_actions` | `symbol` | Available fixes and refactorings with text previews |
| `formatting` | None | Proposed formatting with a four-space tab size |

For a position-based operation, Verona resolves the named declaration with the server's document outline or uses a unique whole-name match. To select a specific textual match, add `"occurrence": 2` for the second occurrence in source order. Lines and UTF-16 columns in the output start at one. End positions are exclusive.

For `code_actions`, Verona sends the server diagnostics that overlap the selected symbol. A diagnostic that ends where the symbol starts or starts where it ends is adjacent and stays out of the request. A point diagnostic counts at the first character and anywhere inside the symbol. A point at the exclusive end stays out, even at the end of the file.

For call hierarchies, `path` and `range` locate each returned symbol. The ranges in `call_sites` belong to `caller_path`. An outgoing call can point to a callee declared in another file. If the caller has more than 200 sites for that call, `call_sites_truncated` is true.

Verona checks the `lsp` and `read` rules for the requested file. It filters returned locations to readable workspace files and withholds an edit proposal if any of its targets are inaccessible. A file that [a `.veronaignore` file excludes](../../docs/user-guide.md#keep-the-agent-away-from-files) is inaccessible, whatever the rules say. The tool returns untrusted evidence. It never executes a server command or applies the suggested changes. To use a proposal, have Verona make the change through its ordinary editing tools and permission checks.

Source files must be UTF-8 and at most 2 MiB. The model learns whether the requested file is missing, could not be read, or is not such a file. Queries have a 30-second deadline. Lists report truncation beyond 200 items. Oversized edits and results above 128 KiB fail without returning a partial edit.

When the server cannot answer, or Verona cannot find out which server handles the file, the model learns only that the server was unavailable or did not support the request, or that the query timed out. Verona also logs one warning, `the language server failed a symbol query`. Check its `failure` field to decide what to do.

- For `server_executable_missing`, install the server or check its command and search path.
- For `server_unavailable`, check that the command runs on its own.
- For `server_disconnected`, check why the server exited. It may print the reason to its standard error.
- For `server_protocol_error`, check that the command and its arguments start a language server on stdio. Verona could not use something the server sent.
- For `timeout`, check whether the server is still indexing the workspace, then ask again.
- For `request_rejected`, check whether the server supports the operation. It answered with an error.
- For `path_unresolved`, check that the user who runs Verona may search each directory above the file, and that no link on the way loops.
- For `path_unsupported`, try another name for the file or its directory. Verona could not write the path as a URI, which is how it names a file to a server. No path on Linux or macOS is known to cause this.

If Verona cannot read the source file, it logs `could not read the source file of a symbol query` instead. The `failure` field is `file_metadata` when Verona could not look the file up, before or after it read it, and `file_read` when it could not open or read it. Check that the user who runs Verona may read the file. Verona logs nothing for a file that is missing, too large or not UTF-8.

These warnings omit the path, the symbol, the server's own text and the operating system's error.

## Feedback after edits

Enable diagnostics in your user settings, or in the project settings of a checkout you have trusted, as for server commands. An untrusted checkout cannot change them. The default mode is `off`.

```toml
[lsp.diagnostics]
mode = "auto"
limit = 10
quiet_ms = 100
timeout_ms = 5000
```

In `auto` mode, Verona compares the file's settled language-server diagnostics before and after a successful built-in edit, multi-edit, or write. The next model request receives one harness notice with the new entries, their one-based positions, and a count of excess entries. An existing diagnostic that moved when a line was inserted keeps its identity. Set `mode = "on_request"` to make the last edit report available through the read-only `lsp_diagnostics` tool for that file and session. A newer settled edit with no new findings clears its prior report.

Feedback uses local UTF-8 source files up to 2 MiB and language servers that publish diagnostics. Other files are skipped without a message. If Verona cannot find out which server handles the file, or the server cannot start, does not accept the document, disconnects, or misses the deadline, the edit result stays intact and the model receives no notice or report for that edit. Each failed collection logs one warning. The `edit` field identifies the phase (`before` or `after`). Check `failure` to decide what to do.

- For `server_executable_missing`, install the server or check its command and search path.
- For `synchronization`, check the server definition and whether the server accepts the document.
- For `server_protocol_error`, check that the command and its arguments start a language server on stdio, and that nothing else prints to its standard output. Verona could not read something the server sent as a protocol message. It closes the connection if it could not tell which request that was for, and otherwise loses only that message.
- For `timeout`, check server responsiveness and consider raising `timeout_ms`. If the log also has the warning `ignored a language server's message that does not decode`, the server may have answered in a form that Verona cannot read.
- For `path_unresolved` and `path_unsupported`, do as for a [symbol query](#symbol-queries). A patch that removes a file and creates another below its old name also logs `path_unresolved`. That needs no repair, and the next edit of the new file is compared as usual.
- For `not_readable`, allow the `read` tool for the file if the model should see its diagnostics. The model may edit the file, but not read it without asking.
- For `path_changed`, find what replaced a link in the file's path during the edit. The path then led to another file.

The `path` field normally reads `[REDACTED]`. [Private logging in development](../../docs/user-guide.md#private-values-in-development) can reveal the workspace-relative path. These warnings omit the executable, error text and file contents in both modes.

Reports contain language-server output from the workspace. The real-clangd test introduces a C error, observes its diagnostic, and verifies that moving the line produces no repeat notice.

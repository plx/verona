# Language-server client

`verona_lsp::client::Client` starts a host-configured language server over stdio. Supply its command and arguments, workspace folders, settings and request deadline. The client answers server configuration, workspace-folder and work-progress requests while other requests are pending. Headless sessions decline server-initiated workspace edits.

Use `open`, `replace` and `close` to synchronize a document. Full-sync servers receive the full text. Incremental servers receive a range covering the previous text in UTF-16 positions. Typed requests use `verona_lsp::protocol`. Dropping a pending request future or reaching its deadline sends a cancellation for that request’s ID. Graceful shutdown sends the protocol’s shutdown request and exit notification and waits for the process.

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

Construct a `Registry` from the layered Verona config and pass it with the workspace directories to `Manager::new`. The first document or client lookup starts the server under the closest containing root. Files in that root using the same server share its process. After a disconnect the next lookup starts a fresh process, repeats initialization, and reopens the current in-memory text of each open document. Closed buffers stay closed. An interrupted request returns its error to the caller.

Executables are located by absolute path or by name in absolute host PATH directories. Project and checkout-local server commands require an explicit trust decision for that checkout. If a binary is missing, a host can provide an `install` array of program and arguments and explicitly enable `with_installation(true)` on its manager. A successful installer must leave the configured binary discoverable. Ordinary lookups use preinstalled binaries by default.

## Feedback after edits

Enable diagnostics in host configuration for the headless run. The default mode is `off`.

```toml
[lsp.diagnostics]
mode = "auto"
limit = 10
quiet_ms = 100
timeout_ms = 5000
```

In `auto` mode, Verona compares the file's settled language-server diagnostics before and after a successful built-in edit, multi-edit, or write. The next model request receives one harness notice with the new entries, their one-based positions, and a count of excess entries. An existing diagnostic that moved when a line was inserted keeps its identity. Set `mode = "on_request"` to make the last edit report available through the read-only `lsp_diagnostics` tool for that file and session. A newer settled edit with no new findings clears its prior report.

Feedback uses local UTF-8 source files up to 2 MiB and language servers that publish diagnostics. An unavailable server or a publication deadline leaves the edit result intact. Reports contain language-server output from the workspace. The real-clangd test introduces a C error, observes its diagnostic, and verifies that moving the line produces no repeat notice.

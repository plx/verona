# Language-server client

`verona_lsp::client::Client` starts a host-configured language server over stdio. Supply its command and arguments, workspace folders, settings and request deadline. The client answers server configuration, workspace-folder and work-progress requests while other requests are pending. Headless sessions decline server-initiated workspace edits.

Use `open`, `replace` and `close` to synchronize a document. Full-sync servers receive the full text. Incremental servers receive a range covering the previous text in UTF-16 positions. Typed requests use `verona_lsp::protocol`. Dropping a pending request future or reaching its deadline sends a cancellation for that request’s ID. Graceful shutdown sends the protocol’s shutdown request and exit notification and waits for the process.

`wait_for_idle` waits for reported work tokens to finish and for a quiet interval. `wait_for_diagnostics` also waits for a diagnostic publication for the document, including an empty result after a successful repair. Both have a deadline. Servers determine when they announce indexing and publish diagnostics.

The independent stdio fixture runs with the normal test suite. With `clangd` on PATH, run the real-server check locally using the same command as CI.

```sh
cargo test -p verona-lsp --locked --test client -- --ignored
```

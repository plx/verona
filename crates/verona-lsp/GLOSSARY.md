# Glossary: verona-lsp

Shared terms, including [paths](../../GLOSSARY.md#paths),
[byte, character and line counts](../../GLOSSARY.md#bytes-characters-and-lines)
and the meanings of [mode](../../GLOSSARY.md#other-words-with-more-than-one-meaning),
and the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- **Server definition**: `Definition` (`crates/verona-lsp/src/registry.rs`):
  a command and literal arguments, the language ids it serves with their
  file extensions, `settings` for the server's configuration requests, and
  an optional `install` command. `rust-analyzer` and `clangd` are built in;
  `[lsp.servers.<name>]` in the execution settings adds or replaces one.
- **Language id**: an LSP language identifier such as `rust` or `cpp`, a
  `String` key of `Definition.languages`. Each extension, written without
  its dot, belongs to exactly one server and language.
- **Registry**: `Registry`, the definitions indexed by extension, plus
  `tools`, the host's opt-in for the `lsp` tool, which only host settings
  can turn on.
- **Root and instance**: `Manager` (`crates/verona-lsp/src/manager.rs`) starts
  one server per root and definition on first use. The deepest root that
  contains a file wins. After a crash it reopens buffers from the last
  accepted edits. `Client` (`crates/verona-lsp/src/client.rs`) is one stdio
  session; dropping it kills the server's process group, including any process
  the server started, because `Manager` builds its command with
  `verona_exec::process::long_lived_command`.
- **Authorized file**: `AuthorizedFile` (`crates/verona-lsp/src/symbols.rs`),
  the canonical path the scheduler approved for one `lsp` call, passed as the
  tool's environment handle. It is built only from a `CheckedPath`, so only
  the permission check can approve a file.
- **File key**: `FileKey` (`crates/verona-lsp/src/uri.rs`), what a document is
  known by. It is the path that a `file` URI names, so every spelling of the
  URI has the same key. Any other URI is its own key.
- **Symbol tool**: `SymbolTool`, the `lsp` tool (`NAME`). The model names a
  symbol and an optional occurrence, never a position. Locations outside
  the call's read filter are hidden, and no operation applies an edit.
- **Close reason**: `CloseReason` (`crates/verona-lsp/src/client.rs`), the
  first failure that ended the connection to a server, and the source of
  `ClientError::Closed`. `broke_protocol` tells a server that sent an invalid
  message from one that exited or lost a pipe.
- A **position** in LSP counts lines and UTF-16 columns from 0. The symbol
  tool and edit diagnostics display both from 1 (`display`,
  `crates/verona-lsp/src/position.rs`). Range ends are exclusive.
- **Edit diagnostics**: `EditDiagnostics`
  (`crates/verona-lsp/src/diagnostics.rs`) compares a `Baseline` taken before
  an edit with the settled diagnostics after it, and reports the new ones as a
  `Report`. `diagnostics::Mode` (`off`, `auto` or `on_request`) says when the
  model sees it. `diagnostics::Settings` is `[lsp.diagnostics]`, read from
  the execution settings like server definitions. Its `quiet_ms` is a
  `Millis` (any number) and `timeout_ms` a `Millis<1>` (at least 1).

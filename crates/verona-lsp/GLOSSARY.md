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
  session; dropping it kills the server process but not its children, and #750
  kills the whole tree.
- **Authorized file**: `AuthorizedFile` (`crates/verona-lsp/src/symbols.rs`),
  the canonical path the scheduler approved for one `lsp` call, passed as the
  tool's environment handle. It is built only from a `CheckedPath`, so only
  the permission check can approve a file.
- **Symbol tool**: `SymbolTool`, the `lsp` tool (`NAME`). The model names a
  symbol and an optional occurrence, never a position. Locations outside
  the call's read filter are hidden, and no operation applies an edit.
- **Position**: an LSP `Position` counts lines from 0 and columns in UTF-16
  code units. The tool shows `line` and `column` from 1, with the column
  still in UTF-16 code units (`span`,
  `crates/verona-lsp/src/symbols/positions.rs`).
- **Edit diagnostics**: `EditDiagnostics`
  (`crates/verona-lsp/src/diagnostics.rs`) compares a `Baseline` taken before
  an edit with the settled diagnostics after it, and reports the new ones as a
  `Report`. `diagnostics::Mode` (`off`, `auto` or `on_request`) says when the
  model sees it. `diagnostics::Settings` is `[lsp.diagnostics]`, read from
  the execution settings like server definitions. Its `quiet_ms` is a `u64`
  and `timeout_ms` a `NonZeroUsize`; #774 reads both as durations.

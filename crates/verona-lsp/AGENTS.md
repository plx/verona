# Agent notes: verona-lsp

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns server definitions (`Registry`), the per-root `Manager`, the stdio
  `Client`, the `lsp` symbol tool and edit diagnostics.
- Spawning and killing process trees is `verona-exec`'s. Today `Client`
  and the installer use `kill_on_drop`, which leaves grandchildren (#750).
- The process environment is `verona-config`'s. Today `search_path`
  (`crates/verona-lsp/src/registry.rs`) reads `PATH` itself (#752).
- Path authorization is `verona-permissions`'. Today
  `AuthorizedFile::new` accepts any `PathBuf` (#771).

## Rules

- Only the host chooses what runs: definitions and `[lsp.diagnostics]`
  from the execution settings, `lsp.tools` from host settings, commands
  without a shell, installers only with `with_installation(true)`.
- The tool reads only the approved file, canonicalized before and after
  opening, hides results outside the read filter, and never applies an
  edit or runs a server command.
- Convert positions only in `crates/verona-lsp/src/symbols/positions.rs`:
  LSP counts from 0, the tool shows both from 1, and columns stay in UTF-16
  units. The model names a symbol, never a position.
- Model-facing limits fail whole, never return part of a result.
- Keep the cause of every failure, even when the model sees "unavailable".
  Today diagnostics' `snapshot` and the symbol tool drop client errors
  with `.ok()`, and the crate logs nothing (a follow-up that #791 lists).

## Types

- `CheckedPath` is what `AuthorizedFile` must come from (#771).
  `[lsp.diagnostics]` durations are integers until #774.

## Tests

- `crates/verona-lsp/tests/` drives Python stub servers (`server.py`,
  `symbols.py`) with `python3`; unit tests sit in `src/`.
- `cargo test -p verona-lsp`
- `cargo clippy -p verona-lsp --all-targets -- -D warnings`
- After a client or protocol change, with `clangd` on `PATH` as CI has:
  `cargo test -p verona-lsp --locked --test client -- --ignored`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).

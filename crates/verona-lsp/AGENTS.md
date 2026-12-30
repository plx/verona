# Agent notes: verona-lsp

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns server definitions (`Registry`), the per-root `Manager`, the stdio
  `Client`, the `lsp` symbol tool and edit diagnostics.
- Spawning and killing process trees is `verona-exec`'s. `Manager` builds
  each server's command with `verona_exec::process::long_lived_command`,
  and the installer runs through `verona_exec::process::run` with the
  manager's timeout (`crates/verona-lsp/src/manager.rs`).
- The process environment is `verona-config`'s. The host passes the
  search path to `Registry::with_search_path`.
- Path authorization is `verona-permissions`': `AuthorizedFile::new`
  takes only a `CheckedPath`. What the model may see is `PathVisibility`'s
  (`crates/verona-tools-fs/src/visibility.rs`).

## Rules

- Only the host chooses what runs: definitions and `[lsp.diagnostics]`
  from the execution settings, `lsp.tools` from host settings, commands
  without a shell, installers only with `with_installation(true)`.
- The tool reads only the approved file, canonicalized again after it is
  read, hides results outside the read filter or that the model may not see,
  and never applies an edit or runs a server command.
- Use `crates/verona-lsp/src/position.rs` for position arithmetic and
  display. LSP counts from 0 and output from 1, with UTF-16 columns.
  Use `diagnostic_intersects` for code actions. The model names a symbol,
  never a position.
- Use `crates/verona-lsp/src/uri.rs` to write or read a file's URI. Compare
  a URI that a server sent by its `FileKey`, never by its text, since servers
  spell one file differently.
- Leave a server's `settings` and arguments out of `Debug`. `Config::section`
  keeps rejected values and `-c` arguments out of `[lsp]` errors.
- Model-facing limits fail whole, never return part of a result.
- Keep the cause of every failure, even when the model sees "unavailable".
  Return it to `verona-core`, which logs its category. A server's message
  that does not decode loses only itself, not the connection. The client logs
  its kind, never its text.

## Types

- `AuthorizedFile` is built only from a `CheckedPath`.
  `[lsp.diagnostics]` durations are `verona_types::Millis`.

## Tests

- `crates/verona-lsp/tests/` drives Python stub servers (`server.py`,
  `symbols.py`), started with `verona_testkit::checkout::python`; unit
  tests sit in `src/`.
- `bazel test //crates/verona-lsp/...`
- `bazel build --config=lint //crates/verona-lsp/...`
- After a client or protocol change, run
  `bazel test //crates/verona-lsp:clangd_test`, which tests the client
  against a pinned `clangd`.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).

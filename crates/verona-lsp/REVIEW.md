# Review notes: verona-lsp

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-lsp`.

- Only the host chooses what runs. Server definitions come from the
  execution settings, so a project adds one only in a trusted checkout;
  `lsp.tools` comes only from host settings (`Registry::from_config`). A
  command resolves to an absolute path or a name in an absolute `PATH`
  entry, takes literal arguments without a shell, and installers run only
  with `with_installation(true)`. Today the crate reads `PATH` itself
  ({{KEY:env-home}}).
- The `lsp` tool reads only the file the scheduler approved: it compares
  the `AuthorizedFile` with the named path, canonicalized before and after
  opening, and refuses a mismatch (`SymbolTool::execute`). Results outside
  the call's read filter are hidden, an edit with an inaccessible target is
  withheld, and nothing applies an edit or runs a server command. Today
  `AuthorizedFile::new` accepts any path ({{KEY:workspace-paths}}).
  ([GLOSSARY.md](GLOSSARY.md))
- LSP positions count lines from 0 and columns in UTF-16 code units; the
  tool shows both from 1, columns still in UTF-16 units. Conversions go
  through `src/symbols/positions.rs`. The model names a symbol and an
  occurrence, never a position.
  ([GLOSSARY.md](../../GLOSSARY.md#bytes-characters-and-lines))
- Model-facing limits fail whole: a source file is UTF-8 and at most
  2 MiB, a query has 30 s, lists stop at 200 with a truncation flag, and an
  edit or result over 128 KiB fails rather than returning part of it.
- A server process starts with `SecretEnvironment` scrubbed. After a crash
  the manager reopens open buffers from their last accepted text, and an
  interrupted request returns its error instead of being retried. Today
  dropping a `Client` kills the server but not its children
  ({{KEY:process-spawn}}).
- The model may see a generic "unavailable", but the cause is not lost.
  Today `snapshot` and the symbol tool drop the client and manager errors
  with `.ok()` and `map_err(|_| ..)`, and the crate logs nothing;
  {{KEY:error-collapse}} files the follow-up. A diagnostics failure leaves
  the edit result intact.
- A change to the client or the server protocol runs the clangd test,
  which is `#[ignore]`d and runs only in CI:
  `cargo test -p verona-lsp --locked --test client -- --ignored`.

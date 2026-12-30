# Review notes: verona-lsp

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-lsp`.

- Only the host chooses what runs. Server definitions and `[lsp.diagnostics]`
  come from the execution settings, so a project sets them only in a trusted
  checkout; `lsp.tools` comes only from host settings
  (`Registry::from_config`). A command resolves to an absolute path or a name
  in an absolute entry of the search path the host passes
  (`Registry::with_search_path`), takes literal arguments without a shell,
  and installers run only with `with_installation(true)`.
- The `lsp` tool reads only the file the scheduler approved: it compares the
  `AuthorizedFile` with the named path, both canonicalized again after the
  file is read, and refuses a mismatch (`SymbolTool::execute`). Results outside
  the call's read filter are hidden, an edit with an inaccessible target is
  withheld, and nothing applies an edit or runs a server command. The tool
  asks its `PathVisibility` about the file and each result, at every link on the
  way, whatever the read filter says. It gives no count of what it left out,
  because one would tell whether a hidden file mentions the symbol. A
  location that cannot be resolved may be hidden, so it is left out the same
  way.
  `AuthorizedFile::new` takes only a `CheckedPath`. ([GLOSSARY.md](GLOSSARY.md))
- One file has many URIs, and a server can send any of them. Only
  `src/uri.rs` turns a path into a URI or back. A URI that a server sent is
  compared by its `FileKey`, never by its text, and a location is checked by
  the path that its URI names (`Scope::visible`). A new message field that
  holds a URI is added to `uri::accept`, or one space in it loses the whole
  message. `uri::accept` never changes text or `data`.
- A message from the server that is JSON but does not decode loses only
  itself, not the connection (`src/client/incoming.rs`). A request that it
  answers fails with the cause, and so does a wait for the document whose
  diagnostics it holds. Only a message that is not JSON-RPC 2.0 or a reply
  without a usable id closes the connection. No caller waits for any other lost message, so
  the client logs its kind, never its URI, its text or the decoding error,
  which can quote both.
- LSP positions use zero-based lines and UTF-16 columns. The tool and edit
  diagnostics display both from 1. Conversions go through `src/position.rs`.
  Code actions include overlapping diagnostics and points inside the
  selected range, including the start and excluding the end. The model
  names a symbol and an occurrence, never a position.
  ([GLOSSARY.md](../../GLOSSARY.md#bytes-characters-and-lines))
- Model-facing limits fail whole: a source file is UTF-8 and at most
  2 MiB, a query has 30 s, lists stop at 200 with a truncation flag, and an
  edit or result over 128 KiB fails rather than returning part of it.
- A server process starts with `SecretEnvironment` scrubbed. After a crash the
  manager reopens open buffers from their last accepted text, and an
  interrupted request returns its error instead of being retried.
  Dropping the manager or a `Client` kills the server's process group, and an
  installer that times out leaves no process behind
  (`dropping_the_manager_kills_the_servers_process_tree` and
  `a_timed_out_installer_leaves_no_process_behind`, `tests/manager.rs`).
- A server's `settings`, `args` and `install` can hold a token. An error
  from reading `[lsp]` keeps the key, its source and what was expected,
  never the rejected value or a `-c` argument (`Config::section`).
  `Definition` and `ClientOptions` have a hand-written `Debug` that leaves
  the three out. `RegistryError::Invalid` quotes only a server's name or a
  file extension.
- The model may see a generic "unavailable", but the cause is not lost.
  Only a file outside the roots or without a known language has no server:
  `Manager::handles` returns any other failure to choose one.
  Edit diagnostics return a `CollectionError`. The symbol tool's
  `ToolError` has the `ManagerError` as its source, or the `SourceError`
  if the source file could not be read or found again after the read.
  `verona-core` logs only a category for each, never server text, a path or
  the operating system's error. A diagnostics failure leaves the edit result
  intact.
- A change to the client or the server protocol passes
  `bazel test //crates/verona-lsp:clangd_test`. It runs the `#[ignore]`d
  tests of `tests/client.rs` against a pinned clangd.

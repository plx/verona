# Review notes: verona-permissions

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-permissions`.

- The decision order in the module docs of `src/matcher.rs` holds: deny
  beats ask beats allow, whatever the rules' layers. Input the matcher
  cannot read fails closed. A command that `shell::parse` does not return
  as `CommandLine::Linear` is `Command::Opaque`, and a path argument that
  is not a string or an array of strings sets `paths_opaque`. Allow rules
  never cover either; deny and ask rules still apply.
  (`opaque_shells_and_inputs_exclude_even_unconditional_allows`)
- The matcher does no I/O and normalizes rule paths lexically. File access
  is authorized only by `PathPolicy::check` or `check_after_unlink`
  (`src/paths.rs`), which resolve symlinks. Today `CheckedPath` has public
  fields, so holding one proves nothing ({{KEY:workspace-paths}}).
  ([GLOSSARY.md](GLOSSARY.md))
- `Authority::of` (`src/provenance.rs`) labels a block untrusted from its
  shape, never its text. A new `ContentBlock` variant that carries tool,
  server or document content is listed there. Today the match ends in
  `_ => Self::Unspecified`, so a new variant never counts as untrusted and
  the compiler does not ask; check it by hand.
- A suggested rule covers exactly the approved call, and `suggest_rule`
  checks it with a fresh `Matcher` before offering it. The fallback
  (headless, timeout, unavailable approver) never remembers, and it denies
  a changed MCP description whatever `Fallback` says. Today the timeout and
  `Fallback::Allow` have no production caller ({{KEY:unwired-features}}).
- `Rule` and its parts are stored formats. Their serde form is the
  `[[permissions.rules]]` configuration, and `RememberedRule` is stored as
  `ToolGrant.remembered_tool_rule` (`crates/verona-core/src/scheduler.rs`),
  which replay reads back. The trust record JSON
  (`<state>/workspace-trust/<project key>.json`) is stored too. A new field
  has `#[serde(default, skip_serializing_if = ..)]`.
- A new variant of `Mode`, `RememberScope`, `Layer` or `ApprovalSource`
  also changes its `verona-protocol` mirror and the conversions in
  `verona-core`. Today the protocol-to-permissions `RememberScope` match in
  `answer` (`crates/verona-core/src/api/approvals.rs`) ends in `_ =>`, and
  `Mode` has three definitions ({{KEY:duplicate-enums}}).
- `ApprovalFiles::persist` (`src/remember.rs`) blocks on a file lock and
  fsync, so async code calls it on a blocking thread, as `persist_approval`
  does. It edits TOML in place, keeps comments, replaces the file
  atomically, and refuses a symlink for shared-project scope. It writes
  the file the loader reads. Today it builds the user file path itself
  ({{KEY:storage-layout}}).
- Claude rule import (`src/claude.rs`) rejects a whole list that holds any
  unsupported entry. Each Claude tool covers every Verona tool that does
  the same thing. Today a bare `Edit` covers only `edit`, while `Edit(path)`
  covers four tools ({{KEY:claude-tool-groups}}).
- `Layer::Managed` and `Ceiling` are reserved for #138: no settings source
  fills them, and a PR neither adds one nor deletes their matcher branches
  ({{KEY:dead-api}}).

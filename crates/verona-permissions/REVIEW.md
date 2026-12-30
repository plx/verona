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
- A new key in `[permissions]` is in `KEYS` (`src/section.rs`). An unknown
  key stops the session, because it can be a misspelled `deny` or `ask`
  list. So a PR that adds a key says that older versions refuse a
  configuration that uses it.
- The matcher does no I/O and normalizes rule paths lexically. File access is
  authorized only by `PathPolicy::check` or `check_after_unlink`
  (`src/paths.rs`), which resolve symlinks. `CheckedPath`'s fields are
  private, so holding one proves the check allowed it.
  ([GLOSSARY.md](GLOSSARY.md))
- `PathPolicy` checks the workspace boundary and the protected patterns at
  every hop. A link outside every root passes only when it leads to a root or
  to a directory above one, since it is then part of another name for the
  root. A change here keeps the tests for such names passing, macOS's `/var`
  among them, and the tests for links that stay inside the workspace.
- `Authority::of` (`src/provenance.rs`) labels every `ContentBlock` variant
  by shape. Check new opaque items separately. OpenAI's `web_search_call`,
  for example, carries outside content and gets `Untrusted(ProviderTool)`.
- A suggested rule covers exactly the approved call, and `suggest_rule` checks
  it with a fresh `Matcher` before offering it. The fallback (headless,
  timeout, unavailable approver) always denies and never remembers
  (`fall_back`, `src/approval.rs`), so only a person's answer can allow a
  call that asks.
- `Rule` and its parts are stored formats. Their serde form is the
  `[[permissions.rules]]` configuration, and `RememberedRule` is stored as
  `ToolGrant.remembered_tool_rule` (`crates/verona-core/src/scheduler.rs`),
  which replay reads back. The trust record JSON
  (`<state>/workspace-trust/<project key>.json`) is stored too. A new field
  has `#[serde(default, skip_serializing_if = ..)]`.
- `Rule`, each struct or struct variant inside it and `RememberedRule` have
  `deny_unknown_fields`, because an ignored field can only make an allow rule
  wider (#1227). A new part of a rule has it too, with a case in
  `an_unknown_field_in_a_rule_or_a_part_of_one_is_an_error` (`src/rule.rs`).
  A PR that adds a field says that older versions refuse a configuration
  that uses it and ignore a stored grant that has it.
- A new variant of `RememberScope`, `Layer` or `ApprovalSource` also
  changes its `verona-protocol` mirror and the conversions in `verona-core`.
  Today the protocol-to-permissions `RememberScope` match in `answer`
  (`crates/verona-core/src/api/approvals.rs`) ends in `_ =>`. A new
  `verona_types::PermissionMode` also needs a `--permission-mode` value in
  `crates/verona-cli/src/args.rs`, which a CLI test checks.
- `ApprovalFiles::persist` (`src/remember.rs`) blocks on a file lock and fsync,
  so async code calls it on a blocking thread, as `persist_approval` does. It
  edits TOML in place, keeps comments, replaces the file atomically, and
  refuses a symlink for shared-project scope. It writes the file the loader
  reads, at the paths `StorageLayout` gives.
- Claude rule import (`src/claude.rs`) rejects a whole list that holds any
  unsupported entry. Both `Edit` and `Edit(path)` cover `EDIT_RULE_TOOLS`,
  including `write`. Check `Read(path)` separately for each effect
  (`tests/claude.rs`).
- `Layer::Managed` and `Ceiling` are reserved for #138: no settings source
  fills them, and a PR neither adds one nor deletes their matcher branches
  (#798).

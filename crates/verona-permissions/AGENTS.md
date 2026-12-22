# Agent notes: verona-permissions

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns rules and the matcher, modes, approvals, remembered rules, path
  policy, workspace trust and Claude rule import. Other crates ask
  `Matcher::decide` and `PathPolicy::check`; none decides access itself.
- Lexical path normalization has one definition, in the home #757 picks,
  which may be below `verona-exec`: this crate does not depend on it. Keep
  no private copy. Today `normalize`
  (`crates/verona-permissions/src/matcher.rs`) copies
  `verona_exec::env::normalize_lexically` (#757).
- The user configuration file path is `verona-config`'s
  (`StorageLayout::user_file`); never build it here.

## Rules

- Fail closed: input the matcher cannot read is `Command::Opaque` or sets
  `paths_opaque`, and no allow rule covers either.
- Before reading the `[permissions]` rules, call `check_keys`
  (`crates/verona-permissions/src/section.rs`), which refuses an unknown
  key. Add a new key to its `KEYS`.
- Authorize file access only with `PathPolicy::check` or
  `check_after_unlink`; the matcher does no I/O. Only they make a
  `CheckedPath`, whose fields stay private.
- Whoever asks the matcher about a checked path also asks about each name in
  `CheckedPath::route`, where a deny or ask rule counts.
- Keep `Authority::of` (`crates/verona-permissions/src/provenance.rs`)
  exhaustive over `ContentBlock`. Check new opaque provider items for
  outside content too.
- `Rule`, `RememberedRule` and the trust record are stored: a new field is
  `#[serde(default)]`. `ApprovalFiles::persist` blocks on a file lock, so
  async code calls it from `spawn_blocking`.
- Keep `deny_unknown_fields` on `Rule`, each of its parts and
  `RememberedRule`: an ignored field can widen an allow rule. Code that only
  reports a recorded decision reads it without the rule, as
  `RecordedDecision` does (`crates/verona-core/src/scheduler.rs`).
- A new `RememberScope`, `Layer` or `ApprovalSource` variant also changes
  its `verona-protocol` mirror and the `verona-core` conversions.
- Keep the Claude tool groups in `crates/verona-permissions/src/claude.rs`.
  Use `rule_tools` for permission rules and `builtin_tools` for agent lists.
- Keep `Layer::Managed`, `Ceiling` and their matcher branches: they are
  reserved for #138, though no settings source fills them.

## Types

- Use `verona_types::PermissionMode`, `ApprovalId`, `ApprovalRequest`,
  `ApprovalSource`, `RememberedRule`, `RememberScope`, `CheckedPath` and,
  for the MCP description id, `McpDescriptionId`.

## Tests

- Unit and property tests sit in `src/`;
  `crates/verona-permissions/tests/claude.rs` covers Claude rule import.
- `cargo test -p verona-permissions`
- `cargo clippy -p verona-permissions --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

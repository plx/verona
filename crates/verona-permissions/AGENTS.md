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
- The user configuration file path is `verona-config`'s. Today
  `ApprovalFiles::new` (`crates/verona-permissions/src/remember.rs`)
  builds it (#753).

## Rules

- Fail closed: input the matcher cannot read is `Command::Opaque` or sets
  `paths_opaque`, and no allow rule covers either.
- Authorize file access only with `PathPolicy::check` or
  `check_after_unlink`; the matcher does no I/O. Today `CheckedPath` has
  public fields, so any crate can forge one (#771).
- Add a new `ContentBlock` variant that carries outside content to
  `Authority::of` (`crates/verona-permissions/src/provenance.rs`) by hand:
  its `_` arm hides it from the compiler.
- `Rule`, `RememberedRule` and the trust record are stored: a new field is
  `#[serde(default)]`. `ApprovalFiles::persist` blocks on a file lock, so
  async code calls it from `spawn_blocking`.
- A new `RememberScope`, `Layer` or `ApprovalSource` variant also changes
  its `verona-protocol` mirror and the `verona-core` conversions.
- A Claude tool name covers every Verona tool that does the same thing.
  Today a bare `Edit` covers only `edit` (`builtin_name`, #744).
- Keep `Layer::Managed`, `Ceiling` and their matcher branches: they are
  reserved for #138, though no settings source fills them.

## Types

- Use `verona_types::PermissionMode`, `ApprovalId`, `ApprovalRequest`,
  `ApprovalSource`, `RememberedRule`, `RememberScope` and `CheckedPath`.
  `mode::Mode` is a deprecated alias. The MCP description id is a hex
  `String` until #761.

## Tests

- Unit and property tests sit in `src/`;
  `crates/verona-permissions/tests/claude.rs` covers Claude rule import.
- `cargo test -p verona-permissions`
- `cargo clippy -p verona-permissions --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

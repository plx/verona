# Agent notes: verona-types

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns shared vocabulary that the data-model spec does not name, and the
  `string_id!` and `validated_string!` macros
  (`crates/verona-types/src/newtype.rs`).
- Keep shared path components in `crates/verona-types/src/layout.rs`
  and shared logging names in `crates/verona-types/src/logging.rs`.
  Leave discovery and environment reads to the callers.
- Each module's doc comment says what the module owns and, under
  `# Rules`, any rules of its own. Read it before you change the module.
  Describe a new type and its rules there, not in the crate docs, this
  file or `REVIEW.md`.
- The ids of spec section 2 stay in `verona_model::id`. A spec-named type
  that moves here keeps its `verona_model` path, as `Timestamp` keeps
  `verona_model::refs::Timestamp`.

## Rules

- Keep `log_escape` in `crates/verona-types/src/logging.rs` shared by the
  checked renderer, `Scrubber::redact_log` and `Escaped`. Keep
  `Scrubber::redact` independent of logging syntax.
- Add a pure helper only as a constructor or method of a type, as
  `FrontMatter::split` is. Refuse one that does I/O.
- A new dependency joins `TYPES_ALLOWED` in
  `crates/verona-core/tests/workspace_layout.rs`. That test checks the
  list, not whether the dependency does I/O.
- Keep `crates/verona-types/src/lib.rs` to the crate-wide docs and one
  block per module, in name order, with a blank line between blocks: its
  `mod` line, then its `pub use` line if it re-exports. Declare a planned
  module, as a stub whose doc comment names its issue, before its PR lands.
- A macro change reaches every type the macros generate, in every crate
  that calls them. Keep the shapes the crate docs define
  (`crates/verona-types/src/lib.rs`): a bare-string serde form, no
  `Deref`, and no `From<String>` on a validated string.
- Macro bodies name every path absolutely (`::core`, `::std`, `::serde`,
  `$crate`). Callers never invoke `__string_newtype_common!`.
- Keep `Eq`, `Ord` and `Hash` exact, as `Borrow<str>` requires. Offer a
  looser comparison as a named method.
- `SystemClock` is the crate's only I/O. Add no other, and keep it out of
  `verona-model` and `verona-content`, which the layout test checks.
- Neither macro is for secrets: both derive `Debug` and display the value.
  A secret type here shows its value through neither `Debug` nor
  `Display` (#755).

## Tests

- Unit tests and doctests live in each module's file in
  `crates/verona-types/src/`.
- `cargo test -p verona-types`
- `cargo clippy -p verona-types --all-targets -- -D warnings`
- After a macro change, `just protocol-bindings` must leave no diff.

See also [REVIEW.md](REVIEW.md).

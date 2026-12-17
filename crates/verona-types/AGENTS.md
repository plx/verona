# Agent notes: verona-types

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns shared vocabulary that the data-model spec does not name, and the
  `string_id!` and `validated_string!` macros
  (`crates/verona-types/src/newtype.rs`).
- Each module's doc comment says what the module owns and, under
  `# Rules`, the rules for changing it. Read it before you change the
  module. This file holds only the rules for the whole crate.
- The ids of spec section 2 stay in `verona_model::id`. A spec-named type
  that moves here keeps its `verona_model` path, as `Timestamp` keeps
  `verona_model::refs::Timestamp`.

## Rules

- A new dependency joins `TYPES_ALLOWED` in
  `crates/verona-core/tests/workspace_layout.rs`. That test checks the
  list, not whether the dependency does I/O.
- `crates/verona-types/src/lib.rs` holds the crate docs, one `mod` line
  per module and one `pub use` line per module that re-exports. rustfmt
  sorts both lists.
- A macro change reaches every generated type, in `verona-roles` and
  `verona-protocol` too. Keep the shapes the crate docs define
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

- Each module carries its own unit tests and doctests.
- `cargo test -p verona-types`
- `cargo clippy -p verona-types --all-targets -- -D warnings`
- After a macro change, `just protocol-bindings` must leave no diff.

See also [REVIEW.md](REVIEW.md).

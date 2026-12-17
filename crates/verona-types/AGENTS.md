# Agent notes: verona-types

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns shared vocabulary that the data-model spec does not name, the
  `string_id!` and `validated_string!` macros
  (`crates/verona-types/src/newtype.rs`), `Blake3Digest`
  (`crates/verona-types/src/digest.rs`), the one BLAKE3 digest type, and
  money: `Usd`, `UsdPerMTok` and `MicroUsd`
  (`crates/verona-types/src/money.rs`).
- Owns wall-clock time (`crates/verona-types/src/time.rs`): `Timestamp`,
  `Clock`, `SystemClock` and `ManualClock`.
- The ids of spec section 2 stay in `verona_model::id`. A spec-named type
  that moves here keeps its `verona_model` path, as `Timestamp` keeps
  `verona_model::refs::Timestamp`.

## Rules

- A new dependency joins `TYPES_ALLOWED` in
  `crates/verona-core/tests/workspace_layout.rs`. That test checks the
  list, not whether the dependency does I/O.
- A macro change reaches every generated type, in `verona-roles` and
  `verona-protocol` too. Keep the shapes the crate docs define
  (`crates/verona-types/src/lib.rs`): a bare-string serde form, no
  `Deref`, and no `From<String>` on a validated string.
- Macro bodies name every path absolutely (`::core`, `::std`, `::serde`,
  `$crate`). Callers never invoke `__string_newtype_common!`.
- Keep `Eq`, `Ord` and `Hash` exact, as `Borrow<str>` requires. Offer a
  looser comparison as a named method.
- Each `compile_fail` example in `crates/verona-types/src/newtype.rs`
  keeps a compiling twin that differs only in its last visible line. Today
  the fences name no error code (#729).
- `SystemClock` is the crate's only I/O. Add no other, and keep it out of
  `verona-model` and `verona-content`, which the layout test checks.
- Each `Timestamp` helper documents its rule at the ends of the `i64`
  range, with unit tests there and before the epoch.
- Neither macro is for secrets: both derive `Debug` and display the value.
  A secret type here shows its value through neither `Debug` nor
  `Display` (#755).
- `Blake3Digest`'s `Display`, `FromStr` and serde stay bare hex, the form
  that names object files and decision hashes. The `blake3:` form is
  reached only by name: `to_prefixed`, `parse_prefixed` and
  `digest::prefixed`. Both parsers accept only 64 lowercase hex digits.
- Money serializes as the bare number it replaced. `Usd` and `UsdPerMTok`
  refuse a negative or non-finite `f64` in every constructor and on
  deserializing, and their arithmetic returns `None` on overflow.

## Tests

- Unit tests and doctests: `crates/verona-types/src/newtype.rs`,
  `crates/verona-types/src/digest.rs`, `crates/verona-types/src/money.rs`
  and `crates/verona-types/src/time.rs`.
- `cargo test -p verona-types`
- `cargo clippy -p verona-types --all-targets -- -D warnings`
- After a macro change, `just protocol-bindings` must leave no diff.

See also [REVIEW.md](REVIEW.md).

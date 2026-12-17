# Agent notes: verona-types

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns shared vocabulary that the data-model spec does not name, the
  `string_id!` and `validated_string!` macros
  (`crates/verona-types/src/newtype.rs`), `Blake3Digest`
  (`crates/verona-types/src/digest.rs`), the one BLAKE3 digest type, with
  `SpillHandle`, its `spill:` form, and money: `Usd`, `UsdPerMTok` and
  `MicroUsd` (`crates/verona-types/src/money.rs`). Owns the fingerprints
  built on `Blake3Digest` in `crates/verona-types/src/fingerprint.rs`, such
  as `McpDescriptionId`.
- The ids of spec section 2 stay in `verona_model::id`. A spec-named type
  that moves here keeps its `verona_model` path, as #762 plans for
  `Timestamp`.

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
- Neither macro is for secrets: both derive `Debug` and display the value.
  A secret type here shows its value through neither `Debug` nor
  `Display` (#755).
- `Blake3Digest`'s `Display`, `FromStr` and serde stay bare hex, the form
  that names object files and decision hashes. The `blake3:` form is
  reached only by name: `to_prefixed`, `parse_prefixed` and
  `digest::prefixed`. Both parsers accept only 64 lowercase hex digits.
- `SpillHandle` writes `spill:<64 hex>`, which the model sees and writes
  back. Keep it byte-identical, and keep its parser taking the bare digest.
- A fingerprint keeps the text form its values are stored in, and its doc
  names that form, what was hashed and where it is stored. `FromStr` and
  `Deserialize` accept only that form.
- Money serializes as the bare number it replaced. `Usd` and `UsdPerMTok`
  refuse a negative or non-finite `f64` in every constructor and on
  deserializing, and their arithmetic returns `None` on overflow.

## Tests

- Unit tests and doctests: `crates/verona-types/src/newtype.rs`,
  `crates/verona-types/src/digest.rs`,
  `crates/verona-types/src/fingerprint.rs` and
  `crates/verona-types/src/money.rs`.
- `cargo test -p verona-types`
- `cargo clippy -p verona-types --all-targets -- -D warnings`
- After a macro change, `just protocol-bindings` must leave no diff.

See also [REVIEW.md](REVIEW.md).

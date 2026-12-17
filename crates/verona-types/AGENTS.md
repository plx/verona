# Agent notes: verona-types

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns shared vocabulary that the data-model spec does not name, the
  `string_id!` and `validated_string!` macros
  (`crates/verona-types/src/newtype.rs`), money: `Usd`, `UsdPerMTok`
  and `MicroUsd` (`crates/verona-types/src/money.rs`), byte sizes:
  `ByteSize` (`crates/verona-types/src/byte_size.rs`), and durations:
  `Millis`, `Secs` and `DurationError`
  (`crates/verona-types/src/duration.rs`).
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
- Money serializes as the bare number it replaced. `Usd` and `UsdPerMTok`
  refuse a negative or non-finite `f64` in every constructor and on
  deserializing, and their arithmetic returns `None` on overflow.
- Keep `ByteSize`'s `Display` exact. Tool descriptions print it and are
  frozen into session preambles, so a changed rule changes stored text.
  Offer a rounded form only as a named method, like `approximate`.
- A duration type reads and writes a bare whole number of its unit. Its
  bounds are checked by `new`, `TryFrom<u64>`, `FromStr` and
  `Deserialize`, and nothing else builds one.

## Tests

- Unit tests and doctests: `crates/verona-types/src/newtype.rs`,
  `crates/verona-types/src/money.rs`,
  `crates/verona-types/src/byte_size.rs` and
  `crates/verona-types/src/duration.rs`.
- `cargo test -p verona-types`
- `cargo clippy -p verona-types --all-targets -- -D warnings`
- After a macro change, `just protocol-bindings` must leave no diff.

See also [REVIEW.md](REVIEW.md).

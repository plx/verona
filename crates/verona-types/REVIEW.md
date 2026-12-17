# Review notes: verona-types

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-types`.

- A new dependency does no I/O, joins `TYPES_ALLOWED` in
  `crates/verona-core/tests/workspace_layout.rs` in the same PR, and the PR
  says why. That test checks the list, not whether a dependency does I/O.
  ([AGENTS.md](../../AGENTS.md#dependency-direction))
- A type here is shared vocabulary that the data-model spec does not name. The
  ids of spec section 2 stay in `verona_model::id`. A spec-named type whose
  definition moves here stays reachable at its `verona_model` path, as #762
  plans for `Timestamp` (a plain re-export from `verona_model::refs`).
  `ObjectRef` stays in `verona_model` and wraps `Blake3Digest` from this
  crate (#760).
  ([AGENTS.md](../../AGENTS.md#types-and-shared-definitions))
- A change to `string_id!` or `validated_string!` changes every type they
  generate, in every crate. The serde form stays a bare string, a
  validated string gains no `From<String>`, and neither kind gains
  `Deref`. The tests in `src/newtype.rs` cover each constructor and the
  JSON form. `ToolCallId`, `ApprovalId` and `CommandId` in
  `verona-protocol` come from `string_id!`, so `just protocol-bindings`
  leaves no diff. ([crate docs](src/lib.rs))
- `Borrow<str>` is sound only while `Eq`, `Ord` and `Hash` compare the inner
  string exactly, as the derives do. A type that compares text loosely, such as
  without case, keeps exact `Eq` and `Hash` and offers the loose comparison as
  a named method, as #772 plans for `MediaType`. ([crate docs](src/lib.rs))
- Macro bodies name every path absolutely (`::core`, `::std`, `::serde`,
  `$crate`), so they expand in any crate whatever it imports. A calling
  crate needs only a `serde` dependency. Callers use the two public
  macros, not the hidden `__string_newtype_common!`.
- `Blake3Digest` keeps its bare-hex `Display`, `FromStr` and serde, which
  stored object paths and decision hashes use, and offers the `blake3:` form
  only by name. `SpillHandle` keeps its `spill:` form, which model-visible
  markers and stored tool results hold, and its parser still takes the bare
  digest the model may write back. A change to any form or to what a parser
  accepts shows that stored values still read. (#760)
- A fingerprint in `src/fingerprint.rs` keeps the text form its values were
  stored in before it was typed, and its tests read a value in that form back
  to the same text and reject malformed ones. `McpDescriptionId` stays bare
  hex: settings files, journals and preambles hold it. (#761)
- A money type serializes exactly as the `f64` or `u64` it replaced, so
  frozen catalogs, budgets and decision records keep their bytes. `Usd` and
  `UsdPerMTok` check finite and non-negative in `new`, `TryFrom` and serde,
  and each operation on them says what it does on overflow
  (`src/money.rs`, #787).
- A secret type here derives no `Debug`, and neither its `Debug` nor its
  `Display` shows the value. Neither macro is for secrets: both derive `Debug`
  and display the value. ([crate docs](src/lib.rs), #755)

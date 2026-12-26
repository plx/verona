# Review notes: verona-types

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-types`.

- A new dependency does no I/O, joins `TYPES_ALLOWED` in
  `crates/verona-core/tests/workspace_layout.rs` in the same PR, and the PR
  says why. That test checks the list, not whether a dependency does I/O.
  ([AGENTS.md](../../AGENTS.md#dependency-direction))
- A type here is shared vocabulary that the data-model spec does not name. The
  ids of spec section 2 stay in `verona_model::id`, except `ProjectId`, which
  `verona-config` makes. A spec-named type whose definition is here stays
  reachable at its `verona_model` path, as `Timestamp` is (a plain re-export
  from `verona_model::refs`).
  ([AGENTS.md](../../AGENTS.md#types-and-shared-definitions))
- A new pure helper is a constructor or method of a type that names what it
  returns, not a free function.
  ([AGENTS.md](../../AGENTS.md#types-and-shared-definitions))
- A change to a module keeps the rules that its doc comment states under
  `# Rules`, such as a serialized form that must not change. A new type is
  described in its module's doc comment, with its rules, not in the crate
  docs, `AGENTS.md` or here. ([AGENTS.md](AGENTS.md))
- A change to `string_id!` or `validated_string!` changes every type they
  generate, in every crate. The serde form stays a bare string, a
  validated string gains no `From<String>`, and neither kind gains
  `Deref`. The tests in `src/newtype.rs` cover each constructor and the
  JSON form. Some `verona-protocol` types come from `string_id!`, so
  `just protocol-bindings` leaves no diff. ([crate docs](src/lib.rs))
- `Borrow<str>` is sound only while `Eq`, `Ord` and `Hash` compare the inner
  string exactly, as the derives do. A type that compares text loosely, such as
  without case, keeps exact `Eq` and `Hash` and offers the loose comparison as
  a named method. ([crate docs](src/lib.rs))
- Macro bodies name every path absolutely (`::core`, `::std`, `::serde`,
  `$crate`), so they expand in any crate whatever it imports. A calling
  crate needs only a `serde` dependency. Callers use the two public
  macros, not the hidden `__string_newtype_common!`.
- `SystemClock` (`src/time.rs`) stays the crate's only read of anything
  outside the process, and the only sanctioned reader of the wall clock for
  a timestamp. `verona-model` and `verona-content` never name it
  (`pure_crates_never_name_the_system_clock` in
  `crates/verona-core/tests/workspace_layout.rs`). ([crate docs](src/lib.rs))
- A secret type here derives no `Debug`, and neither its `Debug` nor its
  `Display` shows the value. Neither macro is for secrets: both derive `Debug`
  and display the value. ([crate docs](src/lib.rs), #755)

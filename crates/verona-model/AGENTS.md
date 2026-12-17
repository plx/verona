# Agent notes: verona-model

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the types of [the data-model spec](../../docs/spec/data-model.md)
  and the reducer `apply` (`crates/verona-model/src/apply.rs`).
- Generated ids are defined only with `define_id!` in
  `crates/verona-model/src/id.rs`, each under a prefix of its own.

## Rules

- A change to a type the spec names cites its section, and the spec edit
  lands first, in the same PR or an earlier one.
- No file system, environment, process or clock, and no dependency
  outside `PURE_ALLOWED`; the layout test checks dependencies and that no
  file names `SystemClock`. Take an `IdGen` for ids and a `Clock` for
  times; `SystemIdGen` is the one clock read. `apply` reads only the event
  and the state.
- Recorded events still read: a new field is `#[serde(default)]`, a
  payload older readers would misread raises its version in
  `version_for_kind`, and unknown data is written back unchanged.
- A value whose constructor proves a check (`LegalCut::validate`, `Scope`)
  gains no other way to be built, and each `compile_fail` doctest has a
  compiling twin. Today the doctests in `crates/verona-model/src/scope.rs`
  and `crates/verona-model/src/cut.rs` lack one, and `Id` is not sealed
  (#729).
- A new id prefix also goes in `VERONA_ID_PREFIXES`
  (`crates/verona-testkit/src/golden.rs`). Today it lacks six (#743).

## Types

- `Timestamp` is defined in `verona_types::time`; spec-facing code names
  it through the plain re-export `verona_model::refs::Timestamp`.
  `ObjectRef` stays here and wraps `verona_types::Blake3Digest`; convert
  with `as_digest` and `From`, never by copying bytes.

## Tests

- Unit tests share `crates/verona-model/src/fold/harness.rs`, because this
  crate cannot use `verona-testkit`. Today test modules copy `round_trip`
  (#756). Property tests live in `crates/verona-model/tests/`.
- `cargo test -p verona-model`
- `cargo clippy -p verona-model --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

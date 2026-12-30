# Agent notes: verona-model

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the types of [the data-model spec](../../docs/spec/data-model.md)
  and the reducer `apply` (`crates/verona-model/src/apply.rs`).
- Generated ids are defined only in the one `define_id!` call in
  `crates/verona-model/src/id.rs`, each under a prefix of its own.
- Use `SessionState::covered_region` in
  `crates/verona-model/src/transition/region.rs` for committed attempts.
  It follows the recorded fold bounds or the resume point before closure,
  including earlier epochs.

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
  gains no other way to be built, and `Id` stays sealed.

## Types

- `Timestamp` is defined in `verona_types::time`; spec-facing code names
  it through the plain re-export `verona_model::refs::Timestamp`.
  `ObjectRef` stays here and wraps `verona_types::Blake3Digest`; convert
  with `as_digest` and `From`, never by copying bytes.
- `RecordedWorkingDirectory` reads any text. Take the directory to use from
  `SessionInfo::working_directory`, and only show or index the text.

## Tests

- Reuse `crates/verona-model/src/fold/harness.rs` and `round_trip` in
  `crates/verona-model/src/testing.rs`. This crate cannot use
  `verona-testkit`. Property tests live in `crates/verona-model/tests/`.
- `bazel test //crates/verona-model/...`
- `bazel build --config=lint //crates/verona-model/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

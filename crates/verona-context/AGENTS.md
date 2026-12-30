# Agent notes: verona-context

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns model limits, output spill, cache placement (`place`), deferred
  tools with `tool_search` and `call_tool`, the archive tools and the
  compaction handoff. Running the loop is `verona-core`'s.
- The `preamble:` source grammar is `verona-provider`'s: build and read
  sources with `PreambleSource` and `RequestSourceRef::preamble` and
  `as_preamble`, never by formatting or comparing text.

## Rules

- Never lose spilled output: store it whole before the model sees head and
  tail. The model reads it back with `verona_types::SpillHandle`.
- Keep native JSON evidence whole in `Spiller::retain_evidence`. Verify its
  identity, length and schema before historical presentation. Never issue
  a text spill handle for a native object.
- Use `fit_to_budget` and `fit_suffix` from `verona_tokens::estimator`
  for token limits. Keep byte limits, line breaks, marker accounting and
  page progress in `Spiller` (`crates/verona-context/src/spill.rs`).
- Enforce a model-visible limit in the unit its schema advertises.
- `place` depends only on the request and the previous plan. Changing its
  element order or mark priorities re-bills every cached prefix: say so in
  the PR.
- A resumed epoch binds only tools its frozen preamble advertised
  (`installed`). `DeferredTools` JSON in the epoch object stays readable.
- Freeze a provider spelling only for a registered mode. In
  `crates/verona-context/src/tool_catalog.rs`, use `FrozenMode::spelling`
  and `complete_sources` for the invocation. Never infer the inverse from
  punctuation or a retained call.
- Search and dispatch never contact a source or run a target; archive tools
  stay bound to one project and session.
- `Spiller` and the archive tools block on the object store and SQLite:
  call them from `spawn_blocking`, as `archive_search` does.

## Types

- Use `verona_types::SpillHandle` and `Blake3Digest`, and `ObjectRef`;
  convert between them with `From`, never by copying bytes. The archive
  tools' project is a `ProjectId`.
- Line numbers are `LineNumber`. Keep the spill JSON: an empty `SpillPage`
  has `None` lines and writes 0, a `ReadWindow` start of 0 reads as line 1,
  and `ElidedLines::Empty` writes a last line one below its first.

## Tests

- Unit tests sit in `src/`; there is no `tests/` directory.
- `bazel test //crates/verona-context/...`
- `bazel build --config=lint //crates/verona-context/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

# Agent notes: verona-context

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns context accounting, model limits, output spill, cache placement
  (`place`), deferred tools with `tool_search` and `call_tool`, the archive
  tools and the compaction handoff. Running the loop is `verona-core`'s.
- The `preamble:` source id grammar has one constructor and one parser.
  Today `crates/verona-context/src/archive.rs` and `tool_search.rs` spell
  `preamble:verona:<tool>` and `preamble:optional-tools` by hand (#777).

## Rules

- Never lose spilled output: store it whole before the model sees head and
  tail, and keep `SpillHandle`'s `spill:<64 hex>` form byte-identical.
- Enforce a model-visible limit in the unit its schema advertises. Today
  `tool_search` advertises 256 characters and checks 256 bytes (#738).
- `place` depends only on the request and the previous plan. Changing its
  element order or mark priorities re-bills every cached prefix: say so in
  the PR.
- A resumed epoch binds only tools its frozen preamble advertised
  (`installed`). `DeferredTools` JSON in the epoch object stays readable.
- Search and dispatch never contact a source or run a target; archive tools
  stay bound to one project and session.
- `Spiller` and the archive tools block on the object store and SQLite:
  call them from `spawn_blocking`, as `archive_search` does.
- `Accountant` and `PathAccount` count baseline tokens; a new caller says
  which kind it needs. Today nothing outside
  `crates/verona-context/src/accounting.rs` uses them, and `verona-core`
  counts requests with its own `RequestCosts` (#773).

## Types

- Use `SpillHandle`, `ObjectRef`, and `verona-tokens`' `ContentDigest` until
  #760. The archive tools' project is a `String` until #784.
- Line numbers are `LineNumber`. Keep the spill JSON: an empty `SpillPage`
  has `None` lines and writes 0, and a `ReadWindow` start of 0 reads as
  line 1.

## Tests

- Unit tests sit in `src/`; there is no `tests/` directory.
- `cargo test -p verona-context`
- `cargo clippy -p verona-context --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

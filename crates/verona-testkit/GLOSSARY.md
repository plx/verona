# Glossary: verona-testkit

Shared terms, including secrets and the generated ids, and the Types table
are in the [root glossary](../../GLOSSARY.md); this file adds this crate's
words.

## Terms

- **Cassette**: a JSON file of recorded HTTP exchanges, `Cassette` of
  `Interaction`s (`crates/verona-testkit/src/cassette.rs`). A response body
  is kept as the chunks that arrived, so a stream replays as a stream.
- **Record and replay**: `Mode::Record` or `Mode::Replay`, not a permission
  mode. `CassetteSession` replays unless `VERONA_RECORD` is set, and refuses
  to record when `CI` is set. `RecordingServer` forwards to the real
  upstream; `ReplayServer` answers from the cassette and opens no outbound
  connection. The adapter under test points its base URL at
  `CassetteSession::uri`.
- **Match mode**: `MatchMode::Strict` replays requests in recorded order
  with equal method, path, query and body, and every interaction must play;
  `MatchMode::Loose` matches method and path in any order.
- **Cassette redactor**: `cassette::Redactor`, what a recording loses. Values
  of `DEFAULT_REDACTED_HEADERS` and `DEFAULT_REDACTED_QUERY_PARAMS` become
  `[REDACTED]`. The shared [scrubber](../../GLOSSARY.md#secrets) removes
  learned values of at least eight bytes and every nonblank `Redactor::secret`
  from the rest of the exchange. `StreamScrubber` checks across response
  chunks. A match starts its marker in the first affected chunk and may
  leave later chunks empty. A partial recording can omit pending chunks.
- **Golden redactor and placeholder**: `golden::Redactor`
  (`crates/verona-testkit/src/golden.rs`) has nothing to do with secrets. It
  replaces generated ids with numbered placeholders such as `[scp_1]`, and RFC
  3339 timestamps with `[timestamp]`. By default it redacts every prefix in
  `verona_model::id::GENERATED_ID_PREFIXES`, which `define_id!` generates.
  `assert_golden!` sorts keys, redacts and snapshots with insta.
- **Scripted provider, script and turn**: `ScriptedProvider`
  (`crates/verona-testkit/src/scripted.rs`) is a `ProviderAdapter`, with
  the adapter id `scripted` by default, that answers each request with the
  next `Turn` of a `Script`. A turn here is one response to one request. A
  failed `Matcher` or a used-up script returns a non-retryable
  `script_mismatch` error, and `assert_finished` reports it. `Chunking`
  splits text and tool arguments into deltas of at most a number of
  characters (Unicode scalar values), or not at all.
- **Fixtures and test clock**: `Fixtures`
  (`crates/verona-testkit/src/golden.rs`) pairs a `SequentialIdGen` with a
  `TestClock`, both starting by default at `FIXTURE_EPOCH_MILLIS`
  (2026-01-01T00:00:00Z). `TestClock` implements `Clock`
  (`verona_types::time`), so a `SessionEnv` takes it directly, and also
  reads `u64` milliseconds. Its tick advances it after every reading.
- **Simulation**: `simulation::run`
  (`crates/verona-testkit/src/simulation.rs`) runs turmoil hosts in
  one-millisecond ticks; the seed fixes host order and link timing, and a
  failure names the seed and tick (`SimulationError`). `JournalCheck`
  checks each new journal event: the next `Seq`, a new id, causes already
  seen, and accepted by the reducer.
- **Borrowed sources**: `tests/e2e/`, `tests/decision-evaluation/`,
  `tests/prompt-regressions/` and `decision-import/` compile as part of
  `verona-core` and `verona-cli`, not of this crate, through `path` entries
  in their `Cargo.toml` files and `#[path]` attributes.
  `decision-import/mod.rs` is also compiled into the `verona` binary
  (`crates/verona-cli/src/decision_import.rs`). The integration tests in
  `verona-config` and `verona-roles` compile `tests/layered-config/mod.rs`
  for a temporary project with an empty config directory.

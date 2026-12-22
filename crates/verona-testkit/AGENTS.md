# Agent notes: verona-testkit

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns shared test tooling: cassettes and replay, golden snapshots and
  `Fixtures`, the scripted provider, simulation and `write_executable`.
  A test helper that several crates need lives here, or behind a
  `test-support` feature in a lower crate this one cannot reach, never in
  a copy per crate (#756).
- Some sources here compile only in other crates. `tests/e2e/` and
  `tests/decision-evaluation/contexts.rs` build as `verona-core` tests;
  `tests/decision-evaluation/runner.rs`, `tests/prompt-regressions/` and
  `decision-import/` build as `verona-cli` code, and
  `decision-import/mod.rs` ships in the `verona` binary. The config and
  role integration tests compile `tests/layered-config/mod.rs`.

## Rules

- CI never records, and replay never leaves the machine. Keep
  `CassetteSession` refusing to record while `CI_ENV` is set, and
  `ReplayServer` answering only from its cassette.
- Review new cassettes line by line for private data. Publish only scrubbed
  chunks, even in a snapshot taken while the response is streaming.
- No secret the tooling holds shows in `Debug`, a panic or a snapshot.
  Keep the manual `Debug` for `Redactor` in
  `crates/verona-testkit/src/cassette.rs`.
- Checked-in cassettes keep loading. A PR that raises `CASSETTE_VERSION`
  converts `crates/verona-testkit/tests/provider_smoke/fixtures/` and
  `crates/verona-decision/tests/cassettes/`.
- `golden::Redactor::default()` reads its id prefixes from
  `verona_model::id::GENERATED_ID_PREFIXES`. Keep no copy of that list here.
- End a `ScriptedProvider` test with `assert_finished`, and a
  `ReplayServer` or `CassetteSession` test with `finish()`. Nothing checks
  on drop.
- Take temporary directories from `tempfile`. Today
  `crates/verona-testkit/src/cassette.rs` and `tests/e2e/scenarios.rs`
  build them by hand (#756).

## Types

- `TestClock` is a `Clock` (`verona_types::time`) that also reads `u64`
  milliseconds, matching `SequentialIdGen`'s start.
- Use `verona_types::secret::Scrubber` and `StreamScrubber` on body bytes in
  `cassette::Redactor`. `golden::Redactor` replaces ids and timestamps.

## Tests

- `cargo test -p verona-testkit`. Borrowed sources run with the crate that
  compiles them: `cargo test -p verona-core --test e2e` or
  `--test engine_api`, and `cargo test -p verona-cli --test run`,
  `--test decision_eval` or `--test decision_import`. The layered config
  fixture runs with `cargo test -p verona-config --test loader --test profiles`
  and `cargo test -p verona-roles --test config`.
- `cargo clippy -p verona-testkit --all-targets -- -D warnings`
- `cargo test -p verona-testkit --test parser_fuzz_shell` crashes with
  SIGSEGV about one run in ten. Rerun it before you blame your change
  (#720).
- Long fuzzing and live provider smoke run only in
  `.github/workflows/parser-fuzz.yml` and `provider-smoke.yml`.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

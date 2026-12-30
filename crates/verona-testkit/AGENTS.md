# Agent notes: verona-testkit

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns shared test tooling: cassettes and replay, golden snapshots and
  `Fixtures`, the scripted provider, simulation, `write_executable`, the
  check that a client follows no redirect, a SOCKS proxy (`socks`), and
  `checkout`: `config_root` makes a config root, `dir_without_git_lookup` a
  directory where looking for `.git` fails, `package_path!` and
  `binary_path!` absolute paths, and `python` the Python for a child.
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
- Take temporary directories from `tempfile`.

## Types

- `TestClock` is a `Clock` (`verona_types::time`) that also reads `u64`
  milliseconds, matching `SequentialIdGen`'s start.
- Use `verona_types::secret::Scrubber` and `StreamScrubber` on body bytes in
  `cassette::Redactor`. `golden::Redactor` replaces ids and timestamps.

## Tests

- `bazel test //crates/verona-testkit/...`. Borrowed sources run with the
  crate that compiles them: `//crates/verona-core:e2e_test` or
  `:engine_api_test`, and `//crates/verona-cli:run_test`,
  `:decision_eval_test` or `:decision_import_test`. The layered config
  fixture runs with `//crates/verona-config:loader_test` and
  `:profiles_test`, and `//crates/verona-roles:config_test`.
- `bazel build --config=lint //crates/verona-testkit/...`
- Long fuzzing and live provider smoke run only in
  `.github/workflows/parser-fuzz.yml` and `provider-smoke.yml`.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

# Review notes: verona-testkit

Apply the [root checklist](../../REVIEW.md) first. These items cover
recording and replaying provider traffic, golden snapshots, the scripted
provider, and the sources other crates compile from here.

- CI never records, and replay never leaves the machine. `CassetteSession`
  (`src/cassette.rs`) refuses `Mode::Record` while `CI_ENV` is set, and
  `ReplayServer` answers only from its cassette. A new server, mode or
  switch keeps both.
  ([provider smoke tests](../../docs/testing/provider-smoke.md))
- A new or re-recorded cassette is read line by line for credentials,
  account ids and private data, because scrubbing has gaps: it covers the
  headers in `DEFAULT_REDACTED_HEADERS`, the query parameters in
  `DEFAULT_REDACTED_QUERY_PARAMS` and each `Redactor::secret`, and works
  chunk by chunk, so a secret split across response chunks stays. A
  provider header that carries a credential joins the default list.
- A secret the test tooling holds, such as a value given to `Redactor::secret`,
  never shows in `Debug` output, a panic message or a snapshot. Check
  that the manual `Debug` for `Redactor` (`src/cassette.rs`) shows only
  the number of secrets in the `secrets` field.
  ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- Checked-in cassettes keep loading: those in `tests/provider_smoke/` and
  `crates/verona-decision/tests/cassettes/`. `Cassette::from_json` refuses
  any version but `CASSETTE_VERSION`, so a PR that raises it, or changes
  the shape so older files fail to parse, converts those files too.
- A golden snapshot changes only when behavior does. `assert_golden!` sorts
  keys and replaces generated ids and RFC 3339 timestamps, so a snapshot that
  shows a raw id or timestamp lacks a redaction rule. The default
  `golden::Redactor` reads its id prefixes from
  `verona_model::id::GENERATED_ID_PREFIXES`, not from a copy.
- A test that uses a `ScriptedProvider` ends with `assert_finished`, and
  one that uses a `ReplayServer` or `CassetteSession` with `finish()`.
  Nothing checks on drop, so without them an unplayed turn or interaction
  passes.
- Other crates compile sources from here: `tests/e2e/` and
  `tests/decision-evaluation/contexts.rs` as verona-core tests, and
  `tests/decision-evaluation/runner.rs`, `tests/prompt-regressions/` and
  `decision-import/` as verona-cli code. `decision-import/mod.rs` is part
  of the `verona` binary (`crates/verona-cli/src/decision_import.rs`), so
  it is reviewed as CLI code. This crate itself never depends on
  verona-core. The config and role tests share `tests/layered-config/mod.rs`.
  Keep their layer values and expectations in each suite.
  ([GLOSSARY.md](GLOSSARY.md))

# Agent notes: verona-telemetry

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns log setup and the redaction hook
  (`crates/verona-telemetry/src/init.rs`), span names and fields, the OTLP
  export and the usage report.
- Own `VERONA_LOG`, `RUST_LOG` and `NO_COLOR`. Use `env_directives` for filters.
- Read `LOG_PRIVATE_ENV_VAR` only in `crates/verona-telemetry/src/init/cli.rs`
  for CLI terminals. Install and warn before disclosure.
- Keep the lock and `Redact` hook in `SecretList`. Use
  `verona_types::secret::Scrubber::redact_log` only at log sinks.

## Rules

- Log content (prompts, model output, tool input and output) only through
  `record_content`, at `TRACE` on `verona_types::CONTENT_TARGET`. At `info` and above,
  show it only as `ContentSummary`.
- Wrap every sink that `LogConfig::build_inner` creates in `Redacting`.
- Keep `ScopedFilter` in `crates/verona-telemetry/src/init/scoped.rs` on
  every sink. Check `log_content` separately from dynamic span directives.
- Pass a `&Secret` to `SecretList::add_credential`, even for short tokens.
  Reserve `add` for inferred values of at least `Scrubber::MIN_LEARNED_BYTES`.
- Use `crates/verona-telemetry/src/init/json.rs` to scrub JSON strings
  and withhold events when a hook returns invalid JSON.
- The OTLP export bypasses the `Redact` hook, so it sends only listed
  metadata. Read frozen objects through the structs in
  `crates/verona-telemetry/src/export/fields.rs`, which name only those
  fields.
- Spans follow committed journal events: `Writer::commit` applies a
  `Batch` only after the append succeeds. A missing object drops a label
  and never fails a commit.
- Change a span name or field in three places together: the table in
  `crates/verona-telemetry/src/span.rs`, `span::names` or `span::fields`,
  and `docs/user-guide.md`. The export also ends spans as `transferred` or
  `detached`, the two values its `ExportOutcome`
  (`crates/verona-telemetry/src/export.rs`) adds to `Outcome`'s.
- Pass a checked `OtlpEndpoint` to `Exporter::otlp`
  (`crates/verona-telemetry/src/export.rs`). Keep the URL out of errors.

## Types

- Keep `BilledTokens` until `span::record_counts` writes span fields or
  `export::fields::counts` converts to signed OTLP attributes.
- `Outcome` (`crates/verona-telemetry/src/span.rs`) is a span's outcome,
  not `verona_model::outcome::Outcome`.
- `UsageReport` keys roles, providers and models by
  `verona_types::{RoleId, ProviderId, ModelId}`, and projects by `String`
  until #784.

## Tests

- Use fresh processes for global setup, as in
  `crates/verona-telemetry/tests/global_init.rs`. Otherwise use
  `LogConfig::build_with_writer`.
- Take temporary directories from `tempfile`. Today two tests in
  `crates/verona-telemetry/src/init.rs` build them by hand (#756).
- `cargo test -p verona-telemetry`
- `cargo clippy -p verona-telemetry --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

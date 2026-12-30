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

- Keep prompts, model output and tool input and output out of all logs.
  Use `ContentSummary` for byte and line counts.
- Wrap every sink that `LogConfig::build_inner` creates in `Redacting`.
- Call `init::finish` only as a process exits.
- Keep `ScopedFilter` in `crates/verona-telemetry/src/init/scoped.rs` on
  every sink. Reject the `verona_types::CONTENT_TARGET` prefix and the
  `notify` module tree even under dynamic span directives.
- Pass a `&Secret` to `SecretList::add_credential`, even for short tokens.
  Reserve `add` for inferred values of at least `Scrubber::MIN_LEARNED_BYTES`.
- Use `crates/verona-telemetry/src/init/json.rs` to scrub JSON strings
  and withhold events when a hook returns invalid JSON.
- Read frozen metadata in `crates/verona-telemetry/src/export/fields.rs`.
  Keep strict OTLP projection in the private `remote` module in `export.rs`.
  OTLP bypasses `Redact`.
- Spans follow committed journal events: `Writer::commit` applies a
  `Batch` only after the append succeeds. Missing metadata never fails a commit.
- Keep the table in `crates/verona-telemetry/src/span.rs`, `span::names`,
  `span::fields` and `docs/user-guide.md` together. Check both sinks'
  labels with `ModelLabels` and `OperationName::registered`.
- Pass a checked `OtlpEndpoint` to `Exporter::otlp`
  (`crates/verona-telemetry/src/export.rs`). Keep the URL out of errors.
  Build its client through `verona_provider::http::BlockingHttpClient` and
  follow no redirect.
- Log a failed export or rejected spans only as an `ExportFailure`
  (`crates/verona-telemetry/src/export/report.rs`). Keep `internal-logs` off,
  and never decode the collector's message.

## Types

- Pass `BilledTokens` to `InvocationFields` setters. Convert to signed
  counts only in `export::remote::counts` for OTLP.
- `Outcome` (`crates/verona-telemetry/src/span.rs`) is a span's outcome,
  not `verona_model::outcome::Outcome`.
- `UsageReport` keys roles, providers and models by
  `verona_types::{RoleId, ProviderId, ModelId}`, and projects by
  `ProjectId`.

## Tests

- Use fresh processes for global setup, as in
  `crates/verona-telemetry/tests/global_init.rs`. Otherwise use
  `LogConfig::build_with_writer`.
- Take temporary directories from `tempfile`.
- `bazel test //crates/verona-telemetry/...`
- `bazel build --config=lint //crates/verona-telemetry/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

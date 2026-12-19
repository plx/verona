# Agent notes: verona-telemetry

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns log setup and the redaction hook
  (`crates/verona-telemetry/src/init.rs`), span names and fields, the OTLP
  export and the usage report.
- Reads `VERONA_LOG`, `RUST_LOG` and `NO_COLOR`; nothing else does. A
  host asks `env_directives` for the log filter.
- `SecretList` is one of three secret scrubbers. #755 keeps one.

## Rules

- Log content (prompts, model output, tool input and output) only through
  `record_content`, at `TRACE` on `CONTENT_TARGET`. At `info` and above,
  show it only as `ContentSummary`.
- Wrap every sink that `LogConfig::build_inner` creates in `Redacting`.
- Add a credential with `SecretList::add_credential`; `add` ignores values
  shorter than `MIN_LEN`.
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
- `Exporter::otlp` refuses an endpoint with credentials, a query or a
  fragment, and its errors never include the URL. Today the check is
  written by hand (#768).

## Types

- Keep `BilledTokens` until `span::record_counts` writes span fields or
  `export::fields::counts` converts to signed OTLP attributes.
- `Outcome` (`crates/verona-telemetry/src/span.rs`) is a span's outcome,
  not `verona_model::outcome::Outcome`.
- `SecretList` holds its values as `String` until #755. `UsageReport` keys
  roles, providers and models by `verona_types::{RoleId, ProviderId,
  ModelId}`, and projects by `String` until #784.

## Tests

- `init` sets the process-wide subscriber once per process, so a test
  that calls it gets its own binary, like
  `crates/verona-telemetry/tests/global_init.rs`. Other tests use
  `LogConfig::build_with_writer`.
- Take temporary directories from `tempfile`. Today two tests in
  `crates/verona-telemetry/src/init.rs` build them by hand (#756).
- `cargo test -p verona-telemetry`
- `cargo clippy -p verona-telemetry --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

# Glossary: verona-telemetry

Shared terms, including secrets and billed tokens, and the Types table are
in the [root glossary](../../GLOSSARY.md); this file adds this crate's
words.

## Terms

- **Content**: prompt text, model output, and tool input and output
  (`crates/verona-telemetry/src/init.rs`). Only `record_content` logs it, at
  `TRACE` on the `verona::content` target (`CONTENT_TARGET`), and only when
  `LogConfig::log_content` is set. At `info` and above, use
  `ContentSummary`, which shows only bytes and lines.
- **Redaction hook**: a `Redact` that rewrites every formatted line before
  any sink sees it. `SecretList` replaces known secrets with `[REDACTED]`,
  also in their JSON-escaped and `Debug`-escaped forms. `add` ignores values
  shorter than `MIN_LEN` (8 bytes); `add_credential` takes any nonblank
  value. It is one of three scrubbers ([secrets](../../GLOSSARY.md#secrets));
  {{KEY:secrets}} keeps one.
- **Filter source**: `FilterSource`, where the level directives came from:
  `LogConfig::filter`, else a nonzero `LogConfig::verbosity`, else
  `VERONA_LOG`, else `RUST_LOG`, else `info`. The CLI computes its own level
  and passes it as `filter`; see its
  [glossary](../verona-cli/GLOSSARY.md).
- **Span**: `session`, `attempt`, `invocation` or `operation`, all at
  `INFO`, named and fielded as `span::names` and `span::fields` list
  (`crates/verona-telemetry/src/span.rs`). A span records only its own id;
  parents show the rest. Its `provider` field is the
  [registration key](../../GLOSSARY.md#provider) from the recorded role
  resolution (`crates/verona-telemetry/src/export/fields.rs`), and
  `input_tokens` is billed input including cache reads and writes.
- **Span outcome**: `Outcome` (`crates/verona-telemetry/src/span.rs`):
  `ok`, `error` or `cancelled`. It is not `verona_model::outcome::Outcome`,
  an attempt's outcome (spec 9). The OTLP export also ends spans as
  `transferred` or `detached`, as bare strings
  (`crates/verona-telemetry/src/export.rs`); {{KEY:store-vocab}} closes the
  set.
- **Operation kind**: `OperationKind`: `tool`, `script`, `job` or `other`.
  The export records `tool` only for a registered tool name, and otherwise
  `other` with the name `unknown`.
- **Export writer**: `export::Writer`, one per live session, opens and ends
  spans from committed journal events, not from the code doing the work.
  `Batch::push` (`crates/verona-telemetry/src/export/events.rs`) selects the
  lifecycle changes of the events being appended, and `Writer::commit`
  applies them once the append succeeds. It is not the session's writer
  ([core glossary](../verona-core/GLOSSARY.md)).
- **Exporter**: `Exporter` sends spans as OTLP/HTTP to one endpoint. It
  checks the URL by hand when built (`Exporter::otlp`);
  {{KEY:otel-endpoint}} validates the CLI flag when parsed and
  {{KEY:http-endpoint}} replaces the check.
- **Trace parent**: `Writer::traceparent`, the W3C `traceparent` of one live
  operation's exported span, which the scheduler hands to the tool
  (`crates/verona-core/src/scheduler.rs`).
- **Usage report**: `UsageReport` (`crates/verona-telemetry/src/usage.rs`),
  billed counts and catalog cost by project, session, role, provider and
  model. It files projects under their
  [project id](../../GLOSSARY.md#session-project-and-workspace), not their
  project key, and its role, provider and model keys are `String`.

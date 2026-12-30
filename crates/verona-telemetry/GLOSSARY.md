# Glossary: verona-telemetry

Shared terms, including secrets and billed tokens, and the Types table are
in the [root glossary](../../GLOSSARY.md); this file adds this crate's
words.

## Terms

- **Development disclosure** is a startup decision for checked private
  fields. See [the terminal requirements](../../docs/user-guide.md#private-values-in-development).
  It precedes dispatch and leaves content and OTLP policy unchanged.
- **Content** includes prompt text, model output, and tool input and output.
  Logs can show byte and line counts through `ContentSummary`
  (`crates/verona-telemetry/src/init.rs`). Every sink drops events with the
  `verona::content` target prefix (`verona_types::CONTENT_TARGET`).
- **Redaction hook**: a `Redact` that checks each formatted event before any
  sink sees it. `SecretList` wraps the shared
  [scrubber](../../GLOSSARY.md#secrets) in a read/write lock so callers can
  add credentials after the subscriber starts. In JSON logs it matches
  decoded string values, including those in span contexts.
- **Filter source**: `FilterSource`, where the level directives came from:
  `LogConfig::filter`, else `VERONA_LOG`, else `RUST_LOG`, else `info`. This
  crate has no mapping from `-v` or `-q`. The CLI computes its own level and
  passes it as `filter`; see its [glossary](../verona-cli/GLOSSARY.md).
- **Span**: `session`, `attempt`, `invocation` or `operation`, all at
  `INFO`, named and fielded as `span::names` and `span::fields` list
  (`crates/verona-telemetry/src/span.rs`). A span records only its own id;
  parents show the rest. `ModelLabels` checks the recorded provider
  [registration key](../../GLOSSARY.md#provider) and model for both sinks.
  `InvocationFields` binds typed late setters to one invocation. Its
  `input_tokens` includes billed cache reads and writes.
- **Span outcome**: `Outcome` (`crates/verona-telemetry/src/span.rs`): `ok`,
  `error` or `cancelled`. It is not `verona_model::outcome::Outcome`, an
  attempt's outcome (spec 9). The OTLP export also ends spans as `transferred`
  or `detached`, the two values `ExportOutcome`
  (`crates/verona-telemetry/src/export.rs`) adds to these three.
- **Operation kind**: `OperationKind`: `tool`, `script`, `job` or `other`.
  A registered request has kind `tool`. Both sinks use `OperationName` to keep
  only reviewed registered spellings. Other names become `unknown`.
  An unregistered request has kind `other`.
- **Export writer**: `export::Writer`, one per live session, opens and ends
  spans from committed journal events, not from the code doing the work.
  `Batch::push` (`crates/verona-telemetry/src/export/events.rs`) selects the
  lifecycle changes of the events being appended, and `Writer::commit`
  applies them once the append succeeds. It is not the session's writer
  ([core glossary](../verona-core/GLOSSARY.md)).
- **Exporter** behavior is configured by `Exporter::otlp`. It sends spans to
  one `OtlpEndpoint`, an alias for `HttpEndpoint<Otlp>` checked when the
  host or CLI parses the URL, and follows no redirect. The private
  `export::remote` adapter limits names and attributes to reviewed metadata
  even during development disclosure.
- **Trace parent**: `Writer::traceparent`, the W3C `traceparent` of one live
  operation's exported span, which the scheduler hands to the tool
  (`crates/verona-core/src/scheduler.rs`).
- **Usage report**: `UsageReport` (`crates/verona-telemetry/src/usage.rs`),
  billed counts and catalog cost by project, session, role, provider and
  model. It files projects under their
  [project id](../../GLOSSARY.md#session-project-and-workspace), a
  `ProjectId`, not their project key, and its role, provider and model keys
  are `RoleId`, `ProviderId` and `ModelId`.

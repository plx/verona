# Review notes: verona-telemetry

Apply the [root checklist](../../REVIEW.md) first. These items cover log
setup, the redaction hook, span conventions and the OpenTelemetry export.

- Prompt text, model output, and tool input and output are content, logged
  only through `record_content`, at `TRACE` on `CONTENT_TARGET`.
  `LogConfig::env_filter` (`src/init.rs`) drops every caller directive for
  that target, so `LogConfig::log_content` is its only switch. A span or
  event at `info` or above shows content only as `ContentSummary`.
  ([GLOSSARY.md](GLOSSARY.md))
- Every sink that `LogConfig::build_inner` creates wraps its writer in
  `Redacting`, so the `Redact` hook sees each line before the sink does,
  and a new sink does too. `SecretList` matches each secret as written,
  JSON-escaped and `Debug`-escaped; a formatter that escapes another way
  adds its form. Credentials go in through `add_credential`, because `add`
  ignores values shorter than `MIN_LEN` (8 bytes). Today `SecretList`
  keeps the values as `String` and is one of three scrubbers
  ({{KEY:secrets}}). ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- The OTLP export does not pass through the `Redact` hook, so it sends only
  listed metadata: ids, registered tool names, provider and model names,
  outcomes and token counts. `src/export/fields.rs` reads frozen objects
  through structs that name only those fields, and `Writer` records a tool
  name it was not given as `unknown`. Prompts, replies, tool arguments and
  results, raw errors and credentials never become attributes, and
  `Writer::traceparent` carries one operation's trace context and no
  baggage. ([user guide](../../docs/user-guide.md#export-session-traces))
- Spans follow committed journal events, not the code doing the work.
  `Batch::push` reads the drafts, and `Writer::commit` applies the batch
  only after the append succeeds, as `Session::commit_recorded` in
  verona-core does; a failed append drops it. Object reads are best effort:
  a missing object leaves out a label and never fails a commit.
- Span names and fields change in three places together: the table in
  `src/span.rs`, the constants in `span::names` and `span::fields`, and
  [the user guide](../../docs/user-guide.md#read-local-session-traces).
  Today the export also ends spans as `transferred` or `detached`, bare
  strings outside `Outcome` (`src/export.rs`) ({{KEY:store-closed-sets}}).
- `Exporter::otlp` refuses an endpoint with credentials, a query or a
  fragment, and its errors never include the URL. Today the check is
  written by hand ({{KEY:http-endpoint}}), and the CLI flag reaches it
  only when an engine is built ({{KEY:otel-endpoint}}).
- `init` installs the process-wide subscriber, which a process can do once.
  A test that calls it gets its own integration-test binary, as
  `tests/global_init.rs` does; other tests build a scoped `Dispatch` with
  `LogConfig::build_with_writer`.

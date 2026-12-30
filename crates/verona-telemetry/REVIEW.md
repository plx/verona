# Review notes: verona-telemetry

Apply the [root checklist](../../REVIEW.md) first. These items cover log
setup, the redaction hook, span conventions and the OpenTelemetry export.

- At every level, spans and events describe content only with
  `ContentSummary`. Check that `ScopedFilter` (`src/init/scoped.rs`) rejects
  the `CONTENT_TARGET` prefix even under dynamic directives and on direct
  event delivery. It also drops file watcher records from `notify` and its
  modules through the log bridge. Check that `verona::context` and
  `notify_client` still work.
  ([GLOSSARY.md](GLOSSARY.md))
- Every sink that `LogConfig::build_inner` creates wraps its writer in
  `Redacting`, so the `Redact` hook sees each line before the sink does, and a
  new sink does too. `SecretList` uses `verona_types::secret::Scrubber` to
  match literal, JSON-escaped and `Debug`-escaped values. A formatter that
  escapes another way adds its form there. Check a label with controls and
  quotes through the facade, including a nested string and a late span
  field in both human and JSON output. Credentials go in through
  `add_credential`, because `add` ignores values shorter than eight bytes.
  ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- Check both JSON sinks with a short credential and a `Debug` value
  containing escapes. Parse the result and verify unrelated keys, numbers
  and booleans. A malformed replacement must withhold the entire event.
- Check OTLP spans in memory with disclosure on and off. Export bypasses
  `Redact`. Keep strict templates and attributes in the private `remote`
  module in `src/export.rs`. Inspect the exact IDs, approved labels,
  outcomes, status and signed counts. A registered alias and a mismatched
  model must remain `unknown` in names and attributes. Keep the frozen
  readers in `src/export/fields.rs` narrow. No local events, tags, prompts,
  replies, tool data, raw errors or credentials reach spans.
  `Writer::traceparent` carries one operation's trace context and no
  baggage. ([user guide](../../docs/user-guide.md#export-session-traces))
- Spans follow committed journal events, not the code doing the work.
  `Batch::push` reads the drafts, and `Writer::commit` applies the batch
  only after the append succeeds, as `Session::commit_recorded` in
  verona-core does; a failed append drops it. Object reads are best effort:
  a missing object gives an unknown label or absent counts and never
  fails a commit.
- At the first observer and both local sinks, check exact registered
  labels, an unregistered built-in name, a registered alias, a model from
  another provider, an omitted count and a numeric zero. A worker change
  keeps the writer's original subscriber for committed spans.
- Span names and fields change in three places together: the table in
  `src/span.rs`, the constants in `span::names` and `span::fields`, and
  [the user guide](../../docs/user-guide.md#read-local-session-traces). The
  export also ends spans as `transferred` or `detached`, the two values
  `ExportOutcome` (`src/export.rs`) adds to `Outcome`'s.
- The CLI parses the traces flag into `OtlpEndpoint` before initializing an
  engine. The `Otlp` policy refuses credentials, queries and fragments.
  Errors name the flag and the rule without repeating the URL.
- `Exporter::otlp` gives the SDK a client that follows no redirect and has a
  time limit, so the headers from the environment and the spans reach only
  the checked endpoint. The client is made on its own thread, because a host
  can build the exporter on an async runtime. The tests in
  `src/export/otlp_tests.rs` run the exporter against real servers.
- A failed export, or a success whose body counts rejected spans, gives one
  local warning, from `ReportingExporter` (`src/export/report.rs`).
  `ExportFailure` holds fixed text and at most a status or a count, so no
  URL, header, response body, redirect target or error text reaches the log.
  `PartialSuccess` leaves out the collector's `error_message`, which can
  quote spans. Check a new variant for this, and check that
  repeated failures stay quiet for `WARNING_INTERVAL`. Never turn on the
  SDK's `internal-logs` feature, because its events hold the URL and the
  body. ([user guide](../../docs/user-guide.md#export-session-traces))
- `init` installs the process-wide subscriber, which a process can do once.
  A test that calls it gets its own integration-test binary, as
  `tests/global_init.rs` does; other tests build a scoped `Dispatch` with
  `LogConfig::build_with_writer`.
- The process can exit while another thread writes a line, which cuts the
  line. Each sink of `init` passes `Gate` (`src/init/gate.rs`) for every line,
  and a new sink does too. `finish` closes that gate for good, so only a
  program that is about to exit calls it, and a dispatch from `LogConfig::build`
  or `build_with_writer` has no gate. Hold no lock of the gate during a write.
  A sink can block for ever, and `finish` must still end at its limit.
  ([tests](src/init/gate/tests.rs), #1538)
- Try each disclosure gate separately in a fresh process. Include a
  scoped dispatcher, both sinks, a failed log bridge after subscriber
  installation, a failed warning and a second setup. Only the CLI may
  supply the trusted stderr warning writer.
- A disabled local session never reads the tool catalog unless it has
  an exporter. Check concurrent first use in both filter orders and the
  case without a subscriber in `src/init/registration_tests.rs`.

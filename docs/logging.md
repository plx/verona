# Add a diagnostic

Use `verona-log` for every diagnostic event, span and field update,
including tests. An answer to a command, a CLI error for the operator
or a [protocol frame](protocol.md) belongs on its existing output path.
For example, `serve` reserves stdout for client messages. Its log can
say that a read failed without repeating the request or response.
Journals, transcripts and cassettes have separate storage rules.

## Write the call

1. Run `just owners Loggable`, then search for the value's type and an
   existing caller. Check the [standard types](../crates/verona-log/README.md#standard-values-in-verona-logs)
   and [optional features](../crates/verona-log/README.md#reviewed-metadata).
   Use `verona-log.workspace = true` under the caller's dependencies if
   needed. A test-only dependency goes under `[dev-dependencies]`.
2. Start with the [read failure](../crates/verona-log/README.md#start-with-a-protected-event).
   The example models an internal file read. Use a literal message and
   pass the original values. Format the attempt in a slot and keep the
   field numeric. Keep the path private.
   Use a category from `ProviderError::kind` or the checked I/O error.
   Preserve the original source for the caller.
3. For a new value, put the policy on its owner. Try a
   [sensitive newtype](../crates/verona-log/README.md#protect-a-newtype),
   a [mixed structure or borrowed view](../crates/verona-log/README.md#derive-an-approved-representation)
   or a [modifier on one binding](../crates/verona-log/README.md#choose-what-to-disclose).
   A variant, collection length or even the presence of a field can
   disclose information. Omit data the observer never needs.
4. For a value known only at completion, [declare a typed late field](../crates/verona-log/README.md#create-and-move-a-span).
   Pass its setter to the worker and leave an unreported count unset.
5. Add a [renderer assertion](../crates/verona-log/README.md#test-a-projection)
   for the public result and a synthetic hidden neighbor. Run the owning
   crate's tests separately with `cargo test -p <crate>` so another consumer
   cannot supply a missing feature. Bazel builds a crate with every feature
   that the workspace asks for. Use `bazel test //crates/verona-log:doc_tests`
   to run the examples.

## Try the two checks

In a disposable checkout, copy the working read failure and sensitive
newtype examples into separate `#[test]` functions in
`crates/verona-log/tests/guide.rs`. Run `bazel test //crates/verona-log:guide_test`
and `just coherence`. Change one line at a time. Rerun both commands
after each change and again after each correction.

- Replace `vl::info!("read started")` with `tracing::info!("read started")`.
  It can compile here because the facade owns the backend. The conventions
  test reports `R9.backend`, the file and line, and `direct backend access`.
  Restore `vl::info!`. Aliases, wrappers, instrument attributes, raw span
  writes and expansion helpers are subject to review and checks too.
- In the `account selected` event, replace the field `account` with
  `public!(account, "Identify the account")`. The conventions test accepts
  the checked call. The compiler reports E0277 because the policy forbids
  the request. Restore `account`. A reason cannot promote sensitive data.
  For a private field, explain the invariant that makes **every** possible
  value safe in release builds and where it is enforced.

Remove the scratch file when done. Keep regression tests for your own
change. Never add a finding to the baseline to silence either check.

## Review a disclosure

In the PR, name the observer, the additional information it can learn,
the invariant that bounds it and the test that would fail if that
invariant broke.

- **Public fields and adapters.** Trace all constructors and conversions.
  Review static text, each branch of a manual projection and each borrowed
  extraction. Converting to `String` or a primitive can lose the original
  policy. A formatter cannot recover it. Check fields before scrubbing,
  then parse the text or JSON sink independently.
- **Correlation.** Name the issuer, versioned domain, component order
  and what matching tags reveal. See [the request ID view](../crates/verona-provider-anthropic/src/client.rs).
  Check separation, missing keys and a restart. A tag links equal inputs
  across sessions in one process. The five [public trace IDs](user-guide.md#read-local-session-traces)
  remain linkable to the journal across launches. Never tag credentials,
  content or a small guessable set.
- **Remote export.** Review the [committed exporter](../crates/verona-telemetry/src/export.rs)
  separately. Local approval grants no export permission. Test the
  complete span names and attributes in memory, including unknown labels,
  a failed append and a resumed session. Check [propagation](user-guide.md#export-session-traces).
- **Backend access.** Account for every changed [reviewed site](../crates/verona-core/tests/conventions/rules/r9/infrastructure.rs)
  and its reason. Keep native dependencies with those owners. Reserve the
  plain `log!` bridge for its fixtures. Dependency messages can contain
  unchecked text, so keep filters narrow. Never enable the reverse
  `tracing/log` or `tracing/log-always` bridge.

Keep credentials and raw prompts, replies and tool data out of calls.
For content use only byte and line counts. The raw switch and emitter
are retired. The CLI's [line scrubber](user-guide.md#read-local-session-traces)
can miss partial or transformed values. It runs after the first observer
and never sees OTLP data.

[Development disclosure](user-guide.md#private-values-in-development)
requires a standalone development build with debug assertions,
`dev-disclosure`, `VERONA_LOG_PRIVATE=1` and a trusted stderr terminal.
A warning must precede disclosure. Other observers can also receive the
private fields. Files, services and shipped binaries stay strict.

## Check the change

Follow the [local setup](../README.md) first.
Run `just coherence` and `just conventions-report` to inspect exact sites.
Review advisory `~R9.review` entries by tracing the value to its origin.
Source checks cannot follow every expansion or infer every receiver.

`just lint` checks resolved paths. The tests of `verona-log` and
`verona-telemetry` exercise the observers. `//bazel/tests:logging_profiles_test`
runs the real CLI with debug assertions and `dev-disclosure`, and without each.
Only one of four terminal cases may reveal the synthetic path. `just ci` includes all of these.
`just cargo-checks` exercises isolated consumers and finds a ban in
`clippy.toml` that no longer resolves. CI runs it when its inputs change.
Before pushing, fetch the base, then run `just coherence-base origin/main`
and `just ci`.

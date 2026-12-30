# Agent notes: verona-decision

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns decision questions, answers, modes and `consult`, the backends
  (rules, local, SubQ, Jev, scripted) and the offline approval `eval`
  data. Decision points and when to consult are `verona-core`'s
  (`crates/verona-core/src/decisions.rs`).
- Send HTTP requests with `verona_provider::http::HttpClient` and cap
  each backend's reply with `HttpResponse::bytes_limited`
  (`crates/verona-provider/src/http.rs`).

## Rules

- A decision never grants a permission or answers an approval, and
  `consult` never fails: a backend error or a contract-breaking answer
  escalates to the LLM.
- `[decision.local]`, `[decision.subq]` and `[decision.jev]` come from host
  settings only. Only the `replay` feature points SubQ or Jev at loopback.
  Keep the full local request URL in `LocalConfig.endpoint` as an
  `HttpEndpoint<ApiRoot>` (`crates/verona-decision/src/local.rs`).
- A new `[decision]` key is added to `DecisionSection`
  (`crates/verona-decision/src/local.rs`), which denies unknown fields, or
  every backend fails to load. Add it, or a new SubQ or Jev key, to
  `DECISION` in `crates/verona-config/src/schema.rs` too.
- Refuse a configured value with `serde::de::Error::invalid_value`. Any
  other message loses what was expected (`FREE_FORM` in the same file).
- Remote replies are bounded and untrusted: errors name the HTTP status,
  never the provider's text.
- Keep `serde_json`'s `float_roundtrip` feature: stored probabilities must
  stay on the same side of their threshold.
- Check normalized probabilities and ties through `DecisionAnswer` in
  `crates/verona-decision/src/answer.rs`. Keep the raw backend scores'
  label-order sum and `1e-5` tolerance in
  `crates/verona-decision/src/system_one.rs`.
- Build a backend that resolves a credential outside async code. Keep
  the key in `verona_types::secret::Secret` through admission.
- Test-only API, such as `ScriptedBackend::then_fail`, sits behind the
  `test-support` feature.

## Types

- `DecisionPointKey`, `Threshold` and `eval::policy::Cutoffs` validate.
  Name a key fixed in code with `DecisionPointKey::from_static`. Costs are
  `Usd`; a wire struct keeps its `f64` and converts with `Usd::new` where it
  is decoded.
- A `timeout_ms` setting is a `verona_types::Millis` whose bounds are its
  range. `SubqTimeout` also types `verona decision-eval --timeout-ms`.

## Tests

- `crates/verona-decision/tests/local.rs`; unit tests sit in `src/`. The
  SubQ cassette `crates/verona-decision/tests/cassettes/subq/snap.json`
  changes only through the ignored, authorized `capture_snap_contract`.
- `bazel test //crates/verona-decision/...`
- `bazel build --config=lint //crates/verona-decision/...`
- After a SubQ or Jev wire change, also run the cassette replay that uses
  the `replay` feature: `bazel test //crates/verona-testkit:provider_smoke_test`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

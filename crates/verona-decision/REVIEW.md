# Review notes: verona-decision

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-decision`.

- A decision never grants a permission or answers an approval: not
  `DecisionMode::Guard`, not an eval `Route`. `consult` never fails. A
  backend error, or an answer that breaks the backend contract, escalates
  to the LLM with an `Escalation` (`src/mode.rs`, `src/backend.rs`). A new
  mode or backend keeps both rules. ([GLOSSARY.md](GLOSSARY.md))
- `[decision.local]`, `[decision.subq]` and `[decision.jev]` are read from
  host settings only, because they hold endpoints and credentials; only
  `rules` comes from every layer. `SubqBackend` and `JevBackend` send a
  pinned `MODEL` to a fixed `ENDPOINT`. Only the `replay` feature points
  them at a loopback server, with a dummy key.
- `DecisionSection` (`src/local.rs`) denies unknown fields and lists
  `points` and `shadow`, which `verona-core` reads
  (`crates/verona-core/src/decisions/roles.rs`, `decisions/shadow.rs`). A
  new `[decision]` key is added there too, or every backend fails to load.
  That key, or a new SubQ or Jev key, is also in `DECISION.known_keys`
  (`crates/verona-config/src/schema.rs`), or the loader warns about it.
- `chat_template_kwargs` can hold a token, so `Config::section` keeps every
  rejected `[decision]` value out of errors. It keeps what was expected only
  from the messages of `serde::de::Error`, so a type with its own check
  refuses a value with `Error::invalid_value`, as `Threshold` does
  (`src/mode.rs`). `LocalConfig` leaves these settings and the prompts out of
  `Debug`. (#1267)
- Remote replies are bounded and untrusted. Bodies are capped
  (`RESPONSE_LIMIT`, `MAX_RESPONSE_BYTES`), an error names the HTTP status but
  never copies the provider's text, and the local backend escalates on a
  missing option score instead of inventing a probability. Check that local,
  SubQ and Jev each pass their cap to `HttpResponse::bytes_limited`.
- Probabilities and confidence round-trip exactly when stored: `serde_json`
  keeps its `float_roundtrip` feature (`Cargo.toml`), so a stored answer
  stays on the same side of its threshold.
- A backend that resolves a credential is built outside async code, because the
  resolver can run helpers (`SubqBackend::from_config`). SubQ and Jev pass
  the same credential to HTTP admission and the request builder.
- The SubQ cassette (`tests/cassettes/subq/snap.json`) changes only
  through `capture_snap_contract`, an ignored test that needs explicit
  authorization and a new output directory.
- Test-only API sits behind a `test-support` feature, as in
  `verona-credentials`. `ScriptedBackend::then_fail` does, and only
  `[dev-dependencies]` enable the feature.

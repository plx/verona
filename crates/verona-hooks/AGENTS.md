# Agent notes: verona-hooks

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns hook points, events, outcomes, the `Registry`, the `command`, `http`
  and `verify_until_green` handlers, and the Claude hooks import. Firing
  hooks during a turn is `verona-core`'s
  (`crates/verona-core/src/hooks.rs`).
- Commands run through `verona-exec` and HTTP hooks through
  `verona_provider::http::HttpClient`; never spawn or build a client here.

## Rules

- Check edited input under the ordinary schema and permission rules.
  Keep `Outcome::validate`, `message_mut` and `context` exhaustive in
  `crates/verona-hooks/src/handler.rs`. Handle each decision explicitly
  in `crates/verona-core/src/hooks/runner.rs`.
- `Request`, `Event` and `Outcome` are recorded as the hook operation's
  input and output and sent to HTTP hooks: keep their tags and snake_case
  names, and change `README.md` with them.
- The Claude command contract follows the current Claude Code hooks page;
  cite it in the PR. An unsupported Claude entry fails validation instead
  of being skipped.
- Load handlers only from the execution settings, and project Claude
  settings only in a trusted workspace (`config::load`).
- An error never shows a command, its arguments or a settings file's text.
  `Config::section` keeps rejected `[hooks]` values out. A field with its own
  check refuses a value with `serde::de::Error::invalid_value` and names
  itself, as `handler_url` does. Never keep a parse error of `serde_json` or
  `regex`, a `ProcessError::Spawn` or the `HttpError` of a request as it is:
  each can quote one of these (`crates/verona-hooks/src/error.rs`).
- The journal stores a failed run's `HandlerError` as its message alone. Keep
  the text of each variant.
- Every point and stop reason in `README.md` comes from a production path.
  Today only a library host fires `session_end`, as `README.md` says: the
  CLI cannot end a session (#399).

## Types

- Keep the exact `HandlerName` from registration through `Request`. Check
  uniqueness only within one `Point` in `Registry::register_when`
  (`crates/verona-hooks/src/handler.rs`).
- Read historical hook inputs as `RecordedHookRequest` before converting
  to `Request`. A blank name must never hide a malformed record.
- A handler's `timeout_secs` is `Secs<1>` (`verona_types::Secs`), so a
  zero fails at load. Read hook URLs as `HttpEndpoint<HookUrl>` in
  `crates/verona-hooks/src/config.rs`.

## Tests

- Unit tests sit in `src/` (`*/tests.rs`); the command tests run
  `crates/verona-hooks/tests/fixtures/claude_command.py` with
  `verona_testkit::checkout::python`.
- `bazel test //crates/verona-hooks/...`
- `bazel build --config=lint //crates/verona-hooks/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).

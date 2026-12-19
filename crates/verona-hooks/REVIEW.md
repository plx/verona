# Review notes: verona-hooks

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-hooks`.

- No outcome grants permission. Edited input goes through the normal
  permission rules, and a Claude `allow` only continues them.
  `Outcome::validate` (`src/handler.rs`) covers each outcome and point,
  including which error wins for blank text at an invalid point. Check
  `message_mut` for redaction, `context` for the next input and
  `notify_editing` in `crates/verona-core/src/hooks/runner.rs` for the
  directive. Keep those matches exhaustive.
- `Request`, `Event` and `Outcome` are stored and spoken. The engine
  stores them as the hook operation's input and output
  (`crates/verona-core/src/hooks/runner.rs`), and an HTTP hook receives
  and returns the same JSON. Their tags (`point`, `outcome`) and
  snake_case names stay compatible, and the README's protocol changes with
  them.
- The Claude command contract follows Claude Code's hook documentation,
  as the tables in `README.md` record: the stdin fields, exit 2 always
  refuses, and `ask` and `defer` withhold the call. A change cites the
  current Claude Code page.
- Handlers come only from trusted layers: `config::load` reads the
  execution settings, and project Claude settings only when
  `config.workspace_trusted()`. An unsupported Claude entry or condition
  fails validation instead of being skipped.
- Handlers are bounded. A command gets a clean environment plus its
  configured entries; each output stream is capped at 64 KiB, and a
  truncated stream fails the handler before any output applies. An HTTP
  hook goes through `HttpClient` with no redirects, retries or
  environment proxies, and a 64 KiB reply cap. A failed `before_tool` run
  blocks the call by default; imported `PreToolUse` defaults to
  `continue`.
- An error never includes a command, its arguments or a settings file's
  contents (`config::Error`). Today `load` replaces `Config::section` errors
  other than a bad URL with a fixed message, losing key, file and line
  (#791), and `Handler::run`
  and `Registry::register` return `String` and `&'static str` (#790).
- Every point and stop reason the README lists comes from a production path.
  Today only tests call `AgentLoop::end_session`, so `session_end` never fires
  in the CLI (#795), and `verona-core` reports every `LoopStop::Stopped` as
  `provider` (#754).

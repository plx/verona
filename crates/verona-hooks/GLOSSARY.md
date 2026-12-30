# Glossary: verona-hooks

Shared terms, including [scope](../../GLOSSARY.md#session-data-model) and
[durations](../../GLOSSARY.md#time), and the Types table are in the
[root glossary](../../GLOSSARY.md).

## Terms

- **Hook point and event**: a `Point` (`crates/verona-hooks/src/handler.rs`)
  is where a handler subscribes: `session_start`, `session_end`,
  `before_tool`, `after_tool`, `user_message`, `stop`, `scope_enter` or
  `scope_close`. An `Event` is what happened there, tagged by `point`. Only
  a library host that calls `AgentLoop::end_session`
  (`crates/verona-core/src/hooks.rs`) delivers `session_end`. CLI sessions
  stay resumable (#399).
- **Handler and registry**: a `Handler` runs for one event and returns an
  `Outcome`. `Registry` keeps registrations in order. A `HandlerName` is
  nonblank and unique at its point. `Request` records the exact name,
  including whitespace and colons, before a run. The engine records
  each run as its own operation, apart from the tool operation it observes.
  `RecordedHookRequest` reads that operation's input, including historical
  blank names that cannot become a `HandlerName`.
- **Outcome**: `continue`, `require_continuation`, `block`, `modify_input`,
  `modify_input_and_add_context` or `add_context`. `Outcome::validate` ties
  each to its points: only `before_tool` can block or edit a call, and only
  `stop` can require a continuation. Edited input still goes through
  permission checks; a hook never approves a call.
- **Failure policy**: `FailurePolicy`, what a failed `before_tool` run does:
  `block` (the default) withholds the call, `continue` moves on. At other
  points a failure never undoes the event.
- **Continuation**: another model turn that a stop handler asks for.
  `max_continuations` (default 1) bounds them per run across all stop
  handlers, as does the run's invocation budget (`Event::can_continue`,
  `Registry::remaining_continuations`).
- **Hook stop reason**: `Stop`: `end_turn`, `interrupted`, `provider`,
  `iteration_limit` or `budget_limit`. `AgentLoop::observe_stop`
  (`crates/verona-core/src/hooks.rs`) reports `LoopStop::Stopped` as
  `provider` and `LoopStop::EndTurn` (including a stop sequence) as
  `end_turn`.
- **Handler kinds**: `[[hooks.handlers]]` entries, tagged by `type`
  (`crates/verona-hooks/src/config.rs`): `command`, a `CommandHook` that
  speaks the Claude Code command contract with the event on stdin; `http`,
  an `HttpHook` that speaks the native protocol; and `verify_until_green`, a
  `VerifyUntilGreen` stop handler whose nonzero exit asks for another turn,
  except 126 and 127, which are failed runs.
  `load` reads them from the execution settings, so an untrusted project
  adds none.
- **Claude command event and matcher**: `CommandEvent`
  (`crates/verona-hooks/src/command/input.rs`) is a Claude Code hook name
  mapped to a point, such as `PreToolUse` to `before_tool`; `PostToolUse`
  and `PostToolUseFailure` both observe `after_tool`. A matcher of `""` or
  `*` matches everything; one made of letters, digits, `_`, `-`, spaces,
  `,` and `|` lists exact tool names; anything else is a regex
  (`Selector`, `crates/verona-hooks/src/config/claude.rs`).
- **Errors** (`crates/verona-hooks/src/error.rs` and
  `crates/verona-hooks/src/config/error.rs`): a failed run is a
  `HandlerError`, a decision that does not apply at its point an
  `OutcomeError`, a handler that cannot be built a `SetupError`, and one that
  the registry refuses a `RegisterError`. `config::load` returns a
  `HookSettingsError`, which holds a `HookEntryError` for one native handler
  or a `ClaudeSettingsError` for a Claude settings file.

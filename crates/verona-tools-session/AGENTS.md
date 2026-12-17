# Agent notes: verona-tools-session

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the tools `update_plan` (`PlanTool`), `submit_plan` (`SubmitPlan`)
  and `ask_user` (`AskUserTool`) in `crates/verona-tools-session/src/`.
  There is no wait tool yet, though the crate description names one.
- The engine side lives in `verona-core`: plan approval
  (`crates/verona-core/src/scheduler/handoff.rs`), plan replay
  (`Session::plan`, `crates/verona-core/src/session/plan.rs`) and the
  `QuestionHost` implementations (`crates/verona-core/src/questions.rs`).
- `Answer` re-exports `verona_protocol::command::QuestionAnswer`. Do not
  define a second answer type.

## Rules

- `submit_plan` requests only `TARGET` and builds its approval text from
  `EXPLANATION` and the saved plan, never from the model's arguments.
- Keep the serde form of `Plan`, `PlanItem` and `Status`. `Session::plan`
  skips a recorded plan it cannot decode, so a rename loses earlier plans
  without an error.
- These tools declare `ToolMeta::read_only()` with
  `ConcurrencyClass::Write`. A tool here that changes the workspace never
  declares `read_only`.
- `verona-core` matches these tools by their `NAME` constants, so a rename
  compiles and breaks `script_target`
  (`crates/verona-core/src/scheduler/scripts.rs`) and other checks (#765).
- `ask_user` returns only an option the question offers or free text it
  allows (`Question::resolve`), and cancellation wins over a pending
  answer.
- Text limits count characters, as the schemas' `maxLength` does, like
  `MAX_TEXT` (`crates/verona-tools-session/src/plan.rs`), which #774
  renames `MAX_TEXT_CHARS`.

## Types

- `QuestionHost::ask` takes the operation id as `&str` until #779. `TARGET`
  is the protocol's `PermissionMode`.

## Tests

- Unit tests sit in `src/`; the engine side is tested in
  `crates/verona-core/src/scheduler/tests/handoff.rs`.
- `cargo test -p verona-tools-session`
- `cargo clippy -p verona-tools-session --all-targets -- -D warnings`
- After a change to `submit_plan` or `Plan`:
  `cargo test -p verona-core --lib scheduler::tests::handoff`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).

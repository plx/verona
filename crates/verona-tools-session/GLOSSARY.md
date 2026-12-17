# Glossary: verona-tools-session

Shared terms and the Types table are in the
[root glossary](../../GLOSSARY.md).

## Terms

- **Plan**: the session's task list, `Plan`
  (`crates/verona-tools-session/src/plan.rs`): ordered `PlanItem`s, each
  with a `Status` (`pending`, `in_progress`, `completed`). `update_plan`
  replaces the whole list, or shows it when called with `{}`. It is not
  plan mode; see
  [plan](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **Plan approval**: `submit_plan` (`SubmitPlan`,
  `crates/verona-tools-session/src/plan/handoff.rs`) asks the user to
  approve the saved plan and switch the session from plan mode to
  accept-edits (`TARGET`). `summary` builds the request from the saved plan
  and the fixed `EXPLANATION`, never from the model's arguments.
- **Question**: `Question` (`crates/verona-tools-session/src/ask_user.rs`),
  what `ask_user` asks: two to four distinct options, numbered from 1, and
  optionally a free-text answer.
- **Answer and answer source**: `Answer` re-exports
  `verona_protocol::command::QuestionAnswer`, an option number or text.
  `AnswerSource` says who chose it: `Client`, `HeadlessDefault` (the
  configured `[ask_user]` answer for an unattended session) or
  `TimeoutDefault`.
- **Question host**: `QuestionHost`, the per-call value `ask_user` reads from
  its environment handle. `QuestionHost::ask` returns only after the answer
  is recorded for the operation.

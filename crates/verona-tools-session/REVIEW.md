# Review notes: verona-tools-session

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-tools-session`.

- `submit_plan` can request only `TARGET` (accept-edits). It takes `{}`, and
  `summary` builds the approval text from `EXPLANATION` and the saved plan,
  quoting the model's task text, never from the model's arguments.
  `verona-core` asks a person for it even when a rule allows it (`review_plan`,
  `crates/verona-core/src/scheduler/handoff.rs`).
- `Plan`, `PlanItem` and `Status` keep their serde form. Each successful update
  is recorded as `plan_update` in the operation's result object
  (`RecordedResult`, `crates/verona-core/src/scheduler.rs`), and
  `Session::plan` (`crates/verona-core/src/session/plan.rs`) replays it. The
  structs deny unknown fields, and `Session::plan` skips an object it cannot
  decode, so renaming or removing a field or status would make earlier plans
  disappear without an error. The status names in `PlanTool::input_schema`
  match `Status`'s serde names.
- The three tools declare `ToolMeta::read_only()`, so they run without approval
  and in plan mode, and keep `ConcurrencyClass::Write`, so a plan update, a
  plan approval or a question never overlaps another call. A tool here that
  changes the workspace does not declare `read_only`.
- `verona-core` matches these tools by their `NAME` constants: it keeps them
  out of scripts (`script_target`,
  `crates/verona-core/src/scheduler/scripts.rs`) and handles them specially in
  `scheduler.rs`, `questions/external.rs` and `decisions/shadow/packet.rs`.
  Renaming one compiles and breaks those checks ({{KEY:tool-names}}).
- `ask_user` returns only a label from the question's own options or a
  free-text answer the question allows (`Question::resolve`), and cancellation
  wins over a pending answer. `QuestionHost::ask` returns after the answer is
  recorded, and an `AnswerCheck` error carries no private form values. Two to
  four options match the `[ask_user]` `default_option` range of 1 to 4
  (`docs/configuration.md`). Today the operation is passed as `&str`
  ({{KEY:operation-id-boundaries}}).
- Text limits are counted in characters, as the schemas' `maxLength` counts.
  ([GLOSSARY.md](../../GLOSSARY.md#bytes-characters-and-lines))

# Review notes: verona-core

Apply the [root checklist](../../REVIEW.md) first. These items cover the
engine: the session writer, the loop and scheduler, the public API and the
conversions to the client protocol.

- Every journal change goes through `Session::commit` (`src/session.rs`):
  the reducer checks the drafts on a copy of the state, and the append
  names the head it expects. `SessionError::HeadMoved` is returned, never
  retried by the loop. What the writer acts on can be rebuilt from the
  journal by `Session::open`. Today pending approvals live only in the
  writer and are lost on restart (#401).
  ([spec 3.5](../../docs/spec/data-model.md#35-reconstruction-is-pure),
  [spec 14.1](../../docs/spec/data-model.md#141-initial-execution-constraint))
- A client command takes effect once. Its events are committed inside
  `Session::with_command`, which stamps `CLIENT_COMMAND_ID` on each, and
  `Receipts` (`src/api/engine.rs`) finds earlier commands only through that
  field. `Engine::open` finds an earlier start by reading each session's
  creation event under `session-start.lock`. A retried id returns the first
  receipt, also after a restart. If the driver spawned by
  `SessionHandle::submit_once` panics or is dropped before answering,
  [`SubmitGuard::drop`](src/api/engine.rs) sends an internal error to
  every waiter.
  ([spec 3.2](../../docs/spec/data-model.md#32-event-envelope),
  [spec 8.1](../../docs/spec/data-model.md#81-a-small-internal-primitive))
- Input and controls apply in the order that clients submitted them.
  `SessionHandle::submit_once` and `send_interruptible_prompt` take a
  [`Place`](src/api/engine/order.rs) before their first await, and hold it
  until the command is applied or rejected. A new command waits for its place
  unless a running turn can wait for it, as for an answer or an interrupt. One
  that waits there can deadlock behind a command that waits for the turn
  (`an_answer_and_an_interrupt_pass_commands_that_wait_for_the_turn`).
  ([protocol reference](../../docs/protocol.md#order-of-commands))
- Nothing is sent before it is frozen and journaled. `prepare` stores the
  request bytes, source map, model config and transformations as objects and
  commits `invocation.prepared`, dispatch intent is committed before the
  request goes out, and a retry resends the frozen bytes (`src/retry.rs`).
  A frozen request that offers hosted search is replaced once
  `search_withdrawn` holds. That is checked before each send, and after each
  command until the answer starts, because an adapter can queue a request.
  After a crash, `recovery::reconcile` records what may have happened in one
  commit and calls no model or tool. A frozen object is read through
  `controls::read_object`, which keeps missing, corrupt and undecodable apart.
  ([spec 13.1](../../docs/spec/data-model.md))
- A request that the harness makes for itself, such as a page summary or a
  compaction handoff, records what it is for as its first source, before any
  context entry. `RequestKind::of` (`src/prepare.rs`) tells the kinds apart by
  the type of this source, so each new kind needs a type of its own and a
  variant there. Code that asks for the last request of a session uses
  `last_conversation_input`, and code that compares requests compares those of
  one `RequestKind`. Neither goes by the role or the model.
  ([#1395](https://github.com/plx/verona/issues/1395),
  [#1424](https://github.com/plx/verona/issues/1424))
- Use the exact mode spelling in the generating request. Verify that a
  retained call pair cannot restore a definition, a fallback is checked
  against the target's permissions and an omitted input cannot dispatch
  (`src/prepare/tools/tests/modes.rs`, #1593).
- A native input is bound to the original epoch, active tool and provider
  projection (`src/prepare/native.rs`). Direct calls and deferred dispatch
  both check the full contract before hooks and again on edits. The
  scheduler never repairs native arguments or accepts a stale binding.
  For native modes compare the package index and exact mode identity even
  if an updated implementation accepts the same arguments.
- The `PackagedTool` callback binds the host's runtime and a frozen
  executable. Verify the package revision and final arguments before
  launch. No worker starts on a denied operation. An interrupted helper
  can have made changes even when no valid response exists.
- The scheduler journals each call's permission decision before the tool
  runs, gives only allowed calls `operation.started`, and commits results
  in the model's call order, even when a batch of reads finishes out of
  order (`src/scheduler.rs`). A new kind of external effect is authorized
  and journaled the same way before it starts.
  ([spec 14.3](../../docs/spec/data-model.md))
- Nobody is asked to approve a call that would be refused anyway.
  `checked_arguments` (`src/scheduler/patch.rs`) refuses a path that the path
  policy or `SchedulerConfig::visibility` rules out before `resolve_permission`
  runs. Both see the path that `tool_info` declares and every path in a patch.
  Each follows the links and finds the disk's own spelling of a name by itself.
  The filter does not see a shell's `cwd`, since its command can go anywhere.
  A scope tool can ask twice. Before each question, `ScopeCall::refused`
  (`src/scope_tools/lifecycle.rs`) goes through the call as if the person had
  allowed it, and `ScopeCall::propose` makes the same checks again after the
  answer. A new check goes into the path that both share.
  ([#873](https://github.com/plx/verona/issues/873),
  [#1453](https://github.com/plx/verona/issues/1453))
- The model reads a refused path as the tools show it, and never where a link
  on the way leads. The words are those for a path with nothing there: a name
  that is refused whatever is behind it decides (`PathPolicy::refused_by_name`),
  in a patch before any other path. `checked_arguments` asks
  `SchedulerConfig::visibility` when the refusal depends on what is there
  (`Refusal::tells_what_is_there`, `src/scheduler/refusal.rs`), also for a
  loop of links. If the filter finds only the loop and no hidden name, the
  policy's words stay (`a_visible_loop_keeps_the_words_of_the_policy`, #1523).
  The record's `denial` keeps the policy's own reason, with the absolute path.
  (`a_refusal_does_not_say_whether_a_hidden_or_protected_file_exists`, #1508)
  A read of a path below a file that the tool may not read, such as `.env/x`,
  gets the words that the registered tool has for a missing path
  (`Tool::missing_path_text`, asked by `nothing_there` in
  `src/scheduler/patch.rs`). A write still says "Not a directory" there.
  (`a_path_below_a_file_that_may_not_be_read_reads_as_one_with_nothing_there`)
- Each approval request has an id of its own. `Approvals::answer`
  (`src/api/approvals.rs`) settles a request by its id alone, so with a shared
  id a late answer to one request settles another, which the person may not
  have seen. A new request about an operation that already has one adds its id
  next to `OperationId::scope_change_approval` in
  `crates/verona-model/src/id.rs`.
  (`an_answer_to_the_first_question_of_a_call_never_settles_the_second`,
  [#1460](https://github.com/plx/verona/issues/1460))
- A native view uses its captured renderer and checked context once, with
  complete selected windows. Historical inspection requires authorization
  for the exact session and operation, rechecks evidence and credentials,
  and never runs the tool or rewrites an old request.
- Every `ToolResult` passes through `redact::result`
  (`src/scheduler/redact.rs`) before the journal or the spill store sees
  it, as the calls in `src/scheduler.rs` and `src/scheduler/scripts.rs`
  do. A new path that stores tool output, and a new text field on
  `ToolResult`, is scrubbed too. The `SecretList` is the host's
  (`SchedulerConfig::secrets`), the same one the log sinks use.
  ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- A wire mirror is converted in one function that names every variant it
  converts from, so a new variant fails to compile rather than at run time:
  `src/stream.rs`, `src/api/transcript.rs` and `src/api/approvals.rs`. The
  permission mode and effort mirrors convert with `verona-protocol`'s `From`
  impls instead.
  ([AGENTS.md](../../AGENTS.md#types-and-shared-definitions))
- A client gets one event for the error of a failed turn: the journaled end of
  the invocation, or one `Ephemeral::Error` that `AgentLoop::report` sends. Its
  text comes from `AgentLoop::client_error` (`src/loop/client_error.rs`), which
  leaves out paths, values of the configuration and text of the conversation. A
  new variant or a cause that it shows needs the same check. The reason that a
  provider has no key comes from `RoleProviders::set_no_key`, which keeps a text
  without paths for clients. Only a caller in the process gets the whole error,
  from `SessionHandle::wait_idle`.
  ([protocol reference](../../docs/protocol.md#errors-of-a-turn), #1440)
- Store calls, file locks and replays run on a blocking thread, never inline on
  a runtime worker, and a `std::sync::Mutex` guard covers in-memory state only,
  never a store call, a file lock or an `.await`.
  [`Engine::open`](src/api/engine.rs) uses a separate opening lock and
  offloads the blocking work. The engine polls writer turns through
  [`off_workers`](src/api/engine/blocking.rs). Check the submitter’s logging
  scope through each poll and the writer’s scope through each commit.
  `Active.writer` is held across an idle writer's commit, so it is a Tokio
  mutex. A subscription reads in bounded batches on the blocking pool, and
  other reads from async code go through `SessionReader::offload`
  (`src/api.rs`). A debug build panics on a replay that runs on a worker.
- The model that a client chooses is recorded by its id, and a child inherits
  the choice by the id that it has in its parent's catalog. The parent keeps
  its catalog and the child gets the current one, where an alias can be another
  model's. A new way to choose or inherit a model goes through `use_model_id`
  (`src/roles.rs`) with the catalog of the session that made the choice.
  (`a_child_of_a_resumed_session_runs_on_the_model_that_its_parent_chose_by_alias`,
  [#1490](https://github.com/plx/verona/issues/1490))
- Adapter behavior is chosen from what the adapter declares, such as
  `ProviderAdapter::dialect`, not by comparing its id with a string. Replay,
  compaction and scope cost take a recorded invocation's dialect from
  `recorded_dialect` (`src/scope_tools/materialize.rs`), which reads the
  recorded `wire_dialect` and falls back to the adapter id only for an input
  recorded without one.
  ([spec 13.1](../../docs/spec/data-model.md))
- A request replays provider-bound content only under the `web_search` offer
  and the edit tools that the content was produced under. `select_tools`
  (`src/scheduler/web_search.rs`) keeps an earlier choice, and starts a new
  epoch when that choice is no longer allowed or the content comes from two of
  them. Any new choice of tools per request goes through it.
  A request is never prepared with hosted search in plan mode or against a
  rule.
  ([spec 4.3](../../docs/spec/data-model.md#43-epochs-and-the-preamble),
  [spec 4.5](../../docs/spec/data-model.md#45-provider-bound-content))
- A tool is recognized by its registered instance or its metadata, as
  `scope_tools::command` does (the advertised name, then `Arc::ptr_eq` against
  `TOOLS`), never by its name alone. File policy, observation and after-edit
  checks use `RegisteredTool::builtin_files`. Check the registered tools
  against the Claude rule groups in `src/scheduler/tests/file_facts.rs`.
- The [loop](src/loop.rs) uses
  [`StopReason::ends_turn`](../verona-provider/src/event.rs) to recognize
  a natural end of turn. Check that a stop sequence and an ordinary end
  take the same path through queued input and [stop hooks](src/hooks.rs).
- The model sees what holds for each open scope: its goal, the contract that
  `scope_finish` checks, and the manuals the scope opened with. A retry and a
  compaction take them out of the context and add them again through
  [`opening`](src/scope_tools/opening.rs), once each and without a grant. A
  retry states the goal itself, in the message that opens the attempt. A
  new way to rebuild the context does the same, and counts them in its size.
  Where it shows a brief, it also says how to read the full goal, if
  [`goals::readable`](src/scope_tools/goals.rs) says that the epoch offers it.
  ([spec 6.1](../../docs/spec/data-model.md#61-records), #1320, #1352,
  #1363)
- An instruction file loads only through `Access`
  ([`src/scheduler/instructions.rs`](src/scheduler/instructions.rs)), at the
  start (`SchedulerConfig::load_instructions`) and later. It refuses a file of
  the checkout that the `read` tool could not read without asking, at any hop.
  The module docs say what counts as the user's file, and why a later load
  reads less of the project than the start. A change there has a test for a
  checkout that holds the user's directory, one inside it and one that the
  user's links lead into. A new load of text from a checkout that no tool call
  asks for goes through `UnaskedReads`
  ([`src/scheduler/reads.rs`](src/scheduler/reads.rs)) too. (#1385)
  Skills, commands and agent profiles use `SchedulerConfig::discovery_gate`
  before reading a definition. `external_imports` never exempts them (#1392).
- A file that joins the context after the start also passes `decide`, which
  alone says whether a file that may be read is loaded, so no caller assumes
  its answer. What a session has loaded comes from its journal and its live
  context, and is kept nowhere else.
  ([spec 4.6](../../docs/spec/data-model.md#46-retention-classes-and-carry),
  #797)
- `tests/workspace_layout.rs` enforces the dependency rules for the whole
  workspace. A PR that edits it changes a rule, so it updates
  [AGENTS.md](../../AGENTS.md#dependency-direction) in the same PR and says
  why, and an entry it adds to `PURE_ALLOWED` or `TYPES_ALLOWED` does no
  I/O.

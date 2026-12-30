# Protocol reference

## Out-of-process clients

Verona protocol version 1 uses JSON-RPC 2.0. Each UTF-8 line contains one frame and ends in a newline. A host can serve one client on process stdin and stdout with `wire::serve_stdio`, or accept Unix filesystem socket connections with `wire::LocalListener` and pass each stream to `wire::serve`. The socket listener accepts clients with the server’s effective user ID. Reserve stdout for protocol frames when using stdio. Launch `verona serve --stdio` as a subprocess, or use `verona serve --socket PATH` to share a Unix listener between local clients.

Initialize each connection and inspect the returned `commands` and `capabilities` arrays. Version 1 offers optional `live_previews` for ephemeral events, `pending_approvals` for permission requests, `structured_questions` for ask-user forms and `attachment_paths` for literal attachment paths. The following exchange uses one JSON object per line. Send the first two requests, then use the returned session ID in the remaining requests.

```jsonl
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"version":1,"capabilities":["live_previews","pending_approvals"]}}
{"jsonrpc":"2.0","id":2,"method":"session/start_session","params":{"command_id":"start/project-review"}}
```

For example, a successful start reply has this form.

```json
{"jsonrpc":"2.0","id":2,"result":{"session":"ses_00112233445566778899aabbccddeeff"}}
```

```jsonl
{"jsonrpc":"2.0","id":3,"method":"session/subscribe","params":{"session":"ses_00112233445566778899aabbccddeeff","after":0}}
{"jsonrpc":"2.0","id":4,"method":"session/send_message","params":{"command_id":"message/1","session":"ses_00112233445566778899aabbccddeeff","content":[{"kind":"text","text":"Summarize the project."}]}}
```

Message `content` is an ordered array of `text`, `image`, `attachment` and `attachment_path` parts. An `attachment` part's `reference` uses mention syntax: a path, an HTTP(S) URL or a line selection such as `src/lib.rs#L2-L7`. An `attachment_path` part names a file or directory by a literal `path` that is never read as mention syntax. For example, `{"kind":"attachment_path","path":"/w/notes#L12"}` attaches the whole file `notes#L12`, while the same text as a `reference` selects line 12 of `notes`. To attach some lines of a text file, add `lines` with an inclusive `start` and `end` counted from 1: `{"kind":"attachment_path","path":"/w/notes#L12","lines":{"start":2,"end":7}}` attaches lines 2 through 7 of `notes#L12`, like a `#L2-L7` selection. A range that starts at 0, ends before it starts or runs past the end of the file is rejected. A relative path in either part is resolved against the project directory.

To find out whether an engine accepts `attachment_path`, offer `attachment_paths` in `initialize`. An engine that accepts the part, including its `lines`, lists the capability in its reply. An earlier engine ignores the capability and rejects the part, so send an `attachment` reference instead. The capability changes nothing else on the connection. A `message_received` event can contain `attachment_path` parts submitted by another client, such as an ACP editor, whether or not your connection offered the capability.

Each command uses the Rust command fields below as named parameters, with `command_id` in the parameters and the command type in the method name. Supported methods include `session/start_session`, `session/resume_session`, `session/send_message`, `session/invoke_command`, `session/set_control`, `session/interrupt` and the two negotiated methods `session/answer_approval` and `session/answer_question`. An RPC `id` correlates a single reply. Reuse the original `command_id` when retrying a command whose reply was lost. If the host fails unexpectedly while applying a command, the request and every retry waiting on the same `command_id` are rejected with an `internal` error. A command rejection carries the correlated engine rejection in `error.data`. Match replies by RPC ID when multiple requests are outstanding. The host keeps processing events and approvals while another command waits for an idle boundary. [Order of commands](#order-of-commands) says which commands wait for each other.

`session/start_session` takes an optional `cwd`. A server works in one directory, so the only path that it accepts is the absolute path of that directory, with its symbolic links resolved. For `verona serve`, that is what `pwd -P` prints in the directory. A relative path gets the error -32602 (invalid parameters). Any other absolute path gets a command rejection, also if it leads to the same directory through a link. If you leave `cwd` out, the session uses the directory of the server.

`session/start_session` also takes an optional `controls` array. Each entry has the form that `session/set_control` takes as `control`. To start a session on another model than the server's, send a `role`, or a `model_override` for the role that the session starts in, which is `main` by default:

```jsonl
{"jsonrpc":"2.0","id":5,"method":"session/start_session","params":{"command_id":"start/2","controls":[{"kind":"model_override","role":"main","provider":"desk","model":"local-demo"}]}}
```

The session then gets the system prompt for that model. If the model has a [small context window](roles.md#local-server-profiles), the session loads some tools through tool search. Neither changes later in the session. If you send `session/set_control` after the session has started, even before its first message, its next turn runs on the new model, with the prompt that the session started with. To get the prompt for another model, start a new session.

The `model` of a `model_override` can be an [alias](configuration.md#your-changes-to-the-model-catalog) from the session's model catalog. Verona then records the model's ID, so the `control_changed` event has the ID and not the name that you sent. Compare its `command`, and not its `model`, to match it to your command. A name that the catalog does not know is recorded as it is. A session that an earlier version recorded can still show an alias. It keeps its model.

| Server notification | Parameters |
| --- | --- |
| `session/event` | One canonical client event from this session |
| `session/approvals` | `session` and the full `pending` array of permission requests |
| `session/questions` | `session` and the full `pending` array of structured questions |
| `session/subscription_error` | `session` and the typed read `error` |
| `session/subscription_closed` | The session whose feed ended |

The connection sends `session/approvals` only with `pending_approvals` and `session/questions` only with `structured_questions`. It drops unnegotiated snapshots even if a custom `WireEngine` includes them in its feed. Each capability also enables its own answer method.

Subscribe again from the last processed durable sequence to reconnect. A live writer includes the pending lists you negotiated. A closed writer replays its durable journal and closes the feed.

`session/subscribe` and `session/resume_session` report a session that cannot be opened in the same way. The `kind` is `unknown_session` if the project has no such session, or if a process was killed before it finished creating the session. Nothing was recorded then, so start a new session. The `kind` is `storage` if the session's file cannot be read, for example because it is damaged or because its permissions do not allow it. That message starts with `reading session` and the ID, and leaves out the path of the file.

`session/start_session` and `session/resume_session` are also refused if Verona cannot open the project's data, such as its index of sessions, if it cannot use the user's [`models.json`](configuration.md#your-changes-to-the-model-catalog), if a setting is not valid, or if no provider can serve the session. The message gives the reason without the path of a file or directory. For a key file or a credential helper that fails, it names the provider. For a configuration file, it names the kind of file, the line and the key, as in `the user configuration file, line 3, column 1: key …`, and leaves out the value. For a file of Claude, such as `.mcp.json`, it gives the file's name without its directory. The commands of `verona`, such as `verona run` and `verona doctor`, name the file.

To answer a pending permission request, send `session/answer_approval` with `command_id`, `session`, the request’s `approval` ID and an `answer` such as `{"kind":"allow_once"}`. Pending approvals belong to the active writer. With [`permissions.approval_timeout_ms`](configuration.md#approval-timeout) set, an unanswered permission request leaves the `pending` array after that time and the call is denied. Use `session/answer_question` for [structured questions](#structured-questions).

Each permission request has an `approval` ID of its own, even when one call needs two answers. A scope tool such as `scope_enter` can ask whether the tool may run and then, once that is allowed, whether to make the change. The list can go from the first request straight to the second with no empty list between them, so tell requests apart by their IDs. An answer to a request that is no longer pending is rejected with the kind `unknown_approval`. It never settles another request.

`session/unsubscribe` takes the session ID and stops its feed. Closing the transport releases the connection’s handles. [Wire API](../crates/verona-protocol/src/wire.rs)

Approvals reach a client only from the active writer. With `pending_approvals` negotiated, each `session/approvals` notification replaces the session's list of pending requests, and an empty list withdraws them. A Rust host watches the same list with `SessionHandle::approvals`. The durable event stream has no approval events, so a replay or a closed writer shows no requests or answers. It shows only their effect on each call: `tool_call_started` follows the settled approval, and a denied call ends with `tool_call_finished` whose `status` is `{"kind":"denied"}`. The request about the change that a scope tool makes is different, because the call is already running: it comes after `tool_call_started`, and if it is denied, the `status` is `{"kind":"failed"}`. A scope tool call that no answer would let through, for example because it names an unknown scope or cut, sends no request at all. It ends as `denied` if Verona would have asked whether the tool may run, and otherwise as `failed`.

The inbound frame limit is 16 MiB. Invalid JSON receives a parse error. Invalid UTF-8 or an oversized frame receives an error and closes the connection. JSON-RPC notifications omit the request ID and receive no reply. A batch returns one array of replies, while server events are separate frames. Requests in a batch apply in order, so a request can name the session that an earlier `session/start_session` or `session/resume_session` in the same batch opened. The host keeps serving other frames and events while a session opens, for example while the first open starts configured MCP servers. Name that session in a separate frame only after its open reply arrives. A `session/subscribe` takes effect before the host reads the next frame, so you can send a command for that session without waiting for the subscribe reply. The exception is a subscribe that follows an open in its batch, because it waits for that open. Other subscriptions keep delivering while the host reads the journal. [JSON-RPC 2.0 specification](https://www.jsonrpc.org/specification)

### Order of commands

A session takes the commands from all its clients in the order that the host receives them. Requests in one batch and in separate frames follow the same rules, so you can send several commands without waiting for the replies. For example, if you set plan mode and then send a message, the turn always starts in plan mode.

| Command | When it applies |
| --- | --- |
| `session/send_message`, `session/invoke_command`, `session/set_control` | After every earlier command for the session is applied or rejected. |
| `session/answer_approval`, `session/answer_question` | At once. |
| `session/interrupt` | At once while a turn runs. While no turn runs, after every earlier command, so it stops the turn that an earlier message starts. If none of them starts a turn, the interrupt is rejected. |

Answers and interrupts go first because an earlier command can wait for the running turn. A local command with a result contract waits until that turn ends, and later messages and controls wait behind it. An interrupt stops only the running turn. It can pass any earlier command that is not applied yet, even a short text message, and a message or a local command that it passes can then start the next turn. To prevent that, wait for the reply to the earlier command before you interrupt.

A rejected command does not stop the ones after it. If a later command is only correct after an earlier one succeeds, wait for the earlier reply before you send it. A repeated `command_id` gives the first result, and it does not wait if that command is already applied. Commands for different sessions do not wait for each other.

Opening a session is not part of this order. A `session/resume_session` for a session that is already open does not wait for its commands. A batch that opens a session holds back its later requests until the open finishes, but not the frames after the batch. Wait for the batch's reply before you send more commands to a session that those later requests name.

## Rust client commands

An in-process client sends a command envelope with a client-chosen string ID and a tagged command. The ID correlates a command with its durable effects or rejection. For example, this envelope changes the permission mode on an existing session.

```json
{
  "id": "plan-mode",
  "command": {
    "type": "set_control",
    "session": "ses_00000000000000000000000000000001",
    "control": {"kind": "permission_mode", "mode": "plan"}
  }
}
```

An `image` part of `send_message` carries base64 `data` and a `media_type` such as `image/png`. The engine compares media types without regard to case or parameters, and rejects a part whose media type is not of the form `type/subtype`, such as `png`, as `invalid_command`. Recorded messages and tool results keep their media type as it was recorded, so a session that recorded such a value before this check still opens and replays.

## Events and reconnects

Send `invoke_command` to run a local Markdown definition registered by the engine host. Supply the target `session`, command `name` and its positional `arguments`. The `name` may start with one `/`. A name that is then empty or has a `/`, `\`, whitespace or a control character is rejected as an invalid command. An optional `input` preserves original spelling and spacing for templates that use the whole input. The optional `grants` array explicitly approves a subset of the definition's requested tools for one contracted attempt.

A command with a result contract enters the scope at an idle boundary. The entry records the template's exact source, rendered goal and contract. `scope_finish` validates the structured value and the durable outcome records its contract check. An explicit `scope_finish` grant for this attempt also satisfies its manual lifecycle approval. A definition without a contract follows the ordinary message path. Reusing a committed command ID returns the existing receipt after reconnection.

| Delivery | What the client receives | Replay |
| --- | --- | --- |
| Durable | A committed journal fact, such as a message receipt or a finished invocation | Carries a session sequence number. Subscribe after the last number processed. |
| Ephemeral | Live output deltas, usage updates, tool progress, notices that are not recorded and the error of a failed turn | Delivered live. The finished invocation contains its coalesced output. |
| Rejected | A command rejection | Returned to the client that submitted the command. |

Durable sequence numbers can skip because the client sees a projection of the journal. Store the last processed sequence number per session. The session reader can catch up after a disconnect and then follow new events. A message receipt establishes that the engine recorded the message. A prepared invocation's input lists the messages presented to the model. An explicit disposition records handling.

The `scope_entered.goal` field contains the display text of the scope’s brief, or the full goal when no brief exists. The reader decodes goals stored as JSON strings, including quotation marks and newlines in the text. Older goals stored as plain UTF-8 text are returned verbatim. Live delivery and replay use the same representation, including for existing sessions.

A `scope_entered` or `scope_closed` event reports a context transition that opens exactly one scope attempt or closes exactly one. A transition that does more is a single journal event, and today the client receives no scope event for it. This happens when `scope_raise` or `scope_rewind` closes several levels, and when `scope_succeed`, `scope_fold` or a `scope_retry` of an open attempt closes one attempt and opens another. It also happens when compaction runs inside a scope, because it closes every open attempt and opens a new one to continue each. Do not wait for a `scope_closed` event for every attempt that was entered. A Rust host can read every attempt from `SessionReader::state`. [#400](https://github.com/plx/verona/issues/400) will decide how clients see these transitions.

The Rust protocol types and their JSON Schema exports define the fields and variants. The session reader exposes committed state, immutable objects and the event subscription. [Commands](../crates/verona-protocol/src/command.rs) · [Events](../crates/verona-protocol/src/event.rs) · [Session reader](../crates/verona-core/src/api.rs)

An ephemeral `notice` event has a `level` and a `text` for the person. Verona sends one when [login capture fails](configuration.md#find-out-why-login-capture-failed). The text gives the reason and leaves out paths, the values of variables and what the shell printed. A subscriber gets it only with `live_previews`. An ACP editor gets it as an `agent_message_chunk`, like a notice that the journal keeps.

A `peer_message_received` event reports a message from another session. Its `sender` and `origin` identify the sending session and its journal event. Its stable `message` and optional `in_reply_to` link the two sides of a task or reply. The event records receipt. The receiving session's frozen invocation records show when it presented that input to the model.

### Errors of a turn

A client gets one event with the error of a failed turn. If a model request failed, that is its `invocation_finished` event, whose `outcome` has the error. For any other error it is an ephemeral `error` event, for example when no provider can serve the role, when a compaction fails, or when the reply breaks its output contract. `error.kind` is `role_resolution` for a role, `storage` if the session could not be read or written, and `internal` otherwise.

The message of an `error` event has no path, credential or text of the conversation. It can therefore say less than the error of `verona run`. The event needs `live_previews`, and a replay does not have it. An ACP editor gets the same message as the error reply to `session/prompt`, and no update for it.

### Tool progress and cancellation

Negotiate `live_previews` and subscribe before submitting work. Between `tool_call_started` and `tool_call_finished`, a running tool can emit `tool_call_progress` with an `operation` ID, an increasing numeric `progress` value and optional `total` and `message`. Track each operation separately. A shell command reports 0 of 1 at dispatch and 1 of 1 when it returns. The final status tells you whether it succeeded.

Progress is best effort. Slow clients may miss updates and replay omits them. Use the durable completion event for the result. An interrupt asks active tools to stop. A process may need time to exit, and a tool that cannot confirm cleanup can have an unknown outcome. Check its effects before retrying.

Rust hosts can set `SchedulerConfig::tool_timeouts` by qualified name. Each entry sets a default and a maximum execution duration. Only a tool whose schema declares `timeout_ms` can request a different duration, and the scheduler's global `timeout` still caps it. Approval and cleanup time are outside this duration.

## Client bindings

Validate a JSON-RPC line with the checked-in JSON Schema, or import `Frame`, `Request`, `Reply`, `Notification` and the domain types from the TypeScript module. `Request` includes notifications sent by clients when the RPC ID is omitted. Generated numeric fields use JavaScript numbers. Keep sequence numbers and numeric request IDs within JavaScript's safe integer range in a JavaScript client. String RPC IDs can cover a larger range. [JSON Schema](../crates/verona-protocol/bindings/protocol.schema.json) · [TypeScript](../crates/verona-protocol/bindings/protocol.ts) · [Client example](../crates/verona-protocol/tests/typescript/client.ts)

After changing a Rust protocol type or wire method, run `just protocol-bindings` and commit both artifacts. The workspace tests regenerate them in memory and compare their contents. They also type-check a client that constructs requests and narrows events by their delivery type.


## Agent Client Protocol

Editors can launch `verona serve --acp` for ACP v1 over stdio. The agent implements `initialize`, `session/new`, `session/load`, `session/prompt` and `session/cancel`. A prompt response follows the whole turn, including tool execution and subsequent model requests. Verona emits `session/update` notifications and calls the editor’s `session/request_permission` method when an operation needs approval. A call that needs two answers, such as `scope_enter` with the default settings, makes two of these requests, one after the other. Both have the `toolCallId` of that call, and each reply settles only its own question. When Verona stops waiting for an answer, for example because the approval timeout passed or the turn ended, it sends a `$/cancel_request` notification with the request’s ID so the editor can close the dialog. The editor may ignore the notification. Verona ignores any later reply to that request, including a `-32800` cancellation error. See the configuration example in the [user guide](user-guide.md#use-verona-from-an-acp-editor).

Run `bazel test //crates/verona-cli:acp_conformance_test` to exercise the production binary from the pinned official Rust SDK client. The client builds in its own Cargo workspace so its JSON serialization features cannot change Verona’s recorded provider requests or generated bindings.

ACP resolves prompt attachments without blocking requests for other sessions. Cancelling while an attachment is still downloading discards the pending message. If a live subscriber falls behind, the editor fills the rest of the turn from committed output. A live notice that such a gap swallowed is lost, because no committed output has it. A turn that fails right after a live notice, before it commits anything else that the editor sees, can lose the notice too.

## Structured questions

Request the `structured_questions` capability during initialization and subscribe to the session before sending a message. Each `session/questions` notification replaces the list of pending questions for that session. Show each question's text, its two to four numbered options and, when `allow_free_text` is true, a text field. A newly attached subscriber receives the outstanding questions immediately. An empty list withdraws earlier questions.

Send `session/answer_question` with the session, operation and a fresh command ID. A one-based choice uses `{"kind":"option","number":2}`. A written response uses `{"kind":"text","text":"My answer"}`. The writer acknowledges the command after committing its message. Retrying that command ID after reconnecting returns the original receipt. A withdrawn operation rejects a new answer.

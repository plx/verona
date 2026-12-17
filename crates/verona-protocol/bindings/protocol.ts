// Generated from verona-protocol by `just protocol-bindings`.

export type ApprovalAnswer = { "kind": "allow_once" } | { "kind": "allow_and_remember",
/**
 * Where to keep the rule.
 */
scope: RememberScope, } | { "kind": "deny",
/**
 * What to tell the model, if anything.
 */
message?: string | null, };

export type ApprovalId = string;

export type ApprovalReason = { "kind": "rule",
/**
 * The rule, in rule syntax.
 */
rule: string,
/**
 * The configuration layer the rule came from.
 */
layer: RuleLayer, } | { "kind": "not_read_only" };

export type ApprovalRequest = {
/**
 * The request's id. The answer names it.
 */
approval: ApprovalId,
/**
 * The operation the call runs as.
 */
operation: string,
/**
 * The tool's full name.
 */
tool: string,
/**
 * What the call does, in brief: its command line, the paths it touches,
 * or its arguments as compact JSON.
 */
summary: string,
/**
 * Why the harness asked.
 */
reason: ApprovalReason,
/**
 * The harness's explanation, such as
 * ``ask: no rule matched and `Bash` is not read-only``.
 */
explanation: string,
/**
 * The allow rule that remembering the approval would add, in rule
 * syntax, such as `allow Bash(command "cargo test")`. When absent, no
 * rule could cover exactly this call, so a client should offer only
 * allowing once and denying.
 */
suggested_rule?: string | null, };

export type ApprovalResolution = {
/**
 * The request's id.
 */
approval: ApprovalId,
/**
 * The answer that applies. A fallback denial carries a message saying
 * why no one answered.
 */
answer: ApprovalAnswer,
/**
 * Who answered.
 */
source: ApprovalSource,
/**
 * The rule added because the person chose to remember, if any.
 */
remembered?: RememberedRule | null, };

export type ApprovalSource = { "kind": "person" } | { "kind": "headless" } | { "kind": "timed_out",
/**
 * The timeout that passed, in milliseconds.
 */
after_ms: number, } | { "kind": "unavailable",
/**
 * The client's reason.
 */
reason: string, };

export type Approvals = {
/**
 * Session issuing the questions.
 */
session: string,
/**
 * Current set. An empty vector withdraws previously shown questions.
 */
pending: Array<PendingApproval>, };

export type ClientCommand = {
/**
 * The command's id. Submitting the same id again does nothing more.
 */
id: CommandId,
/**
 * What to do.
 */
command: Command, };

export type ClientEvent = { "delivery": "durable" } & DurableEvent | { "delivery": "ephemeral" } & EphemeralEvent | { "delivery": "rejected" } & Rejection;

export type Command = { "type": "start_session",
/**
 * The working directory. The engine's own when absent.
 */
cwd?: string | null,
/**
 * Controls to set before the first message, in order.
 */
controls?: Array<Control>, } | { "type": "resume_session",
/**
 * The session.
 */
session: string, } | { "type": "send_message",
/**
 * The session.
 */
session: string,
/**
 * The message, in order.
 */
content: Array<InputPart>, } | { "type": "invoke_command",
/**
 * The session that will run a registered local command.
 */
session: string,
/**
 * Exact registered name, optionally prefixed with a slash.
 */
name: string,
/**
 * Positional arguments after tokenization.
 */
arguments?: Array<string>,
/**
 * Original argument text when available for whole-input substitutions.
 */
input?: string | null,
/**
 * Requested tool grants the invoking client explicitly authorizes for this attempt.
 */
grants?: Array<string>, } | { "type": "interrupt",
/**
 * The session.
 */
session: string, } | { "type": "answer_approval",
/**
 * The session.
 */
session: string,
/**
 * The request being answered.
 */
approval: ApprovalId,
/**
 * The answer.
 */
answer: ApprovalAnswer, } | { "type": "answer_question",
/**
 * Session that issued the question.
 */
session: string,
/**
 * The ask-user operation being answered.
 */
operation: string,
/**
 * A numbered option or a permitted free-text alternative.
 */
answer: QuestionAnswer, } | { "type": "set_control",
/**
 * The session.
 */
session: string,
/**
 * The control and its new value.
 */
control: Control, } | { "type": "shutdown",
/**
 * The session to stop. Every session when absent.
 */
session?: string | null, };

export type CommandId = string;

export type Control = { "kind": "role",
/**
 * The role's name.
 */
role: string, } | { "kind": "model_override",
/**
 * The role to pin, such as `main` or `summarizer`.
 */
role: string,
/**
 * The provider, such as `anthropic`.
 */
provider: string,
/**
 * The model, as the provider names it.
 */
model: string,
/**
 * The reasoning effort, replacing any from preferences.
 */
effort?: Effort | null, } | { "kind": "clear_model_override",
/**
 * The role.
 */
role: string, } | { "kind": "permission_mode",
/**
 * The mode.
 */
mode: PermissionMode, };

export type Disposition = "completed" | "failed" | "abandoned" | "unwound" | "superseded" | "continued";

export type Durable = { "type": "session_started", } | { "type": "session_resumed", } | { "type": "session_ended",
/**
 * Why it stopped.
 */
reason: EndReason, } | { "type": "message_received",
/**
 * The message's id.
 */
message: string,
/**
 * The message, in order.
 */
content: Array<InputPart>, } | { "type": "peer_message_received",
/**
 * The message ID shared by both journals.
 */
message: string,
/**
 * The sending session.
 */
sender: string,
/**
 * Its message.sent event when the source was recorded.
 */
origin?: string | null,
/**
 * The message this answers.
 */
in_reply_to?: string | null,
/**
 * The received message in order.
 */
content: Array<InputPart>, } | { "type": "control_changed",
/**
 * The control and its new value.
 */
control: Control, } | { "type": "invocation_started",
/**
 * The invocation's id. Deltas and the finished event name it.
 */
invocation: string,
/**
 * The scope attempt the invocation works for, if any.
 */
attempt?: string | null,
/**
 * The role the model serves, such as `main`.
 */
role: string,
/**
 * The provider, such as `anthropic`.
 */
provider: string,
/**
 * The model, as the provider names it.
 */
model: string,
/**
 * The reasoning effort asked of the model, if any.
 */
effort?: Effort | null, } | { "type": "invocation_finished",
/**
 * The invocation's id.
 */
invocation: string,
/**
 * How it ended.
 */
outcome: InvocationOutcome,
/**
 * The output parts, indexed as the deltas were.
 */
output?: Array<OutputPart>,
/**
 * The invocation's token counts.
 */
usage?: Usage, } | { "type": "tool_call_started",
/**
 * The operation that tracks the call.
 */
operation: string,
/**
 * The invocation whose output made the call.
 */
invocation: string,
/**
 * The provider's id for the call.
 */
call: ToolCallId,
/**
 * The tool's full name.
 */
tool: string,
/**
 * The arguments the model gave, as JSON matching the tool's input
 * schema.
 */
arguments: JsonValue, } | { "type": "tool_call_finished",
/**
 * The operation that tracked the call.
 */
operation: string,
/**
 * How it ended.
 */
status: ToolCallStatus,
/**
 * The result.
 */
result: ToolOutput, } | { "type": "approval_requested" } & ApprovalRequest | { "type": "approval_resolved" } & ApprovalResolution | { "type": "scope_entered",
/**
 * The scope: the goal.
 */
scope: string,
/**
 * The attempt: this execution of the goal.
 */
attempt: string,
/**
 * The attempt this one runs inside, if any.
 */
parent_attempt?: string | null,
/**
 * The earlier attempt of the same scope this one retries, if any.
 */
retry_of?: string | null,
/**
 * The goal's text.
 */
goal: string, } | { "type": "scope_closed",
/**
 * The attempt's scope.
 */
scope: string,
/**
 * The attempt that closed.
 */
attempt: string,
/**
 * How it ended.
 */
disposition: Disposition,
/**
 * The outcome it produced, if any.
 */
outcome?: string | null,
/**
 * A one-line summary of the outcome, if any.
 */
headline?: string | null, } | { "type": "notice" } & Notice;

export type DurableEvent = {
/**
 * The session the event belongs to.
 */
session: string,
/**
 * The sequence number of the journal event this shows. Resume after it.
 */
seq: number,
/**
 * The id of the journal event this shows.
 */
id: string,
/**
 * When the harness recorded the event, in milliseconds since the Unix
 * epoch. Display only: order comes from `seq`.
 */
recorded_at_ms: number,
/**
 * The client command that caused the event, when one did. A client
 * matches its commands to their effects through it.
 */
command?: CommandId | null,
/**
 * What happened.
 */
event: Durable, };

export type Effort = "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max";

export type EndReason = { "kind": "shutdown" } | { "kind": "failed",
/**
 * What went wrong.
 */
error: ErrorInfo, };

export type Ephemeral = { "type": "block_started",
/**
 * The invocation producing the block.
 */
invocation: string,
/**
 * The block's position in the finished output.
 */
index: number,
/**
 * The block as it arrived.
 */
part: OutputPart, } | { "type": "block_stopped",
/**
 * The invocation producing the block.
 */
invocation: string,
/**
 * The block's position in the finished output.
 */
index: number, } | { "type": "tool_arguments_delta",
/**
 * The invocation producing the call.
 */
invocation: string,
/**
 * The tool call's block.
 */
index: number,
/**
 * The fragment, which can end in the middle of a JSON token.
 */
json: string, } | { "type": "reasoning_summary_delta",
/**
 * The invocation producing the summary.
 */
invocation: string,
/**
 * The reasoning block.
 */
index: number,
/**
 * The summary part in that block.
 */
part: number,
/**
 * The new text.
 */
text: string, } | { "type": "text_delta",
/**
 * The invocation producing it.
 */
invocation: string,
/**
 * The output part the text extends: its index in the finished
 * event's `output`.
 */
index: number,
/**
 * The new text.
 */
text: string, } | { "type": "reasoning_delta",
/**
 * The invocation producing it.
 */
invocation: string,
/**
 * The output part the text extends: its index in the finished
 * event's `output`.
 */
index: number,
/**
 * The new text.
 */
text: string, } | { "type": "tool_call_progress",
/**
 * The operation running the call.
 */
operation: string,
/**
 * How much is done. It increases with each update.
 */
progress: number,
/**
 * The total amount, if known.
 */
total?: number | null,
/**
 * A short message, if any.
 */
message?: string | null, } | { "type": "usage_updated",
/**
 * The invocation.
 */
invocation: string,
/**
 * Its counts so far.
 */
usage: Usage, } | { "type": "notice" } & Notice | { "type": "error",
/**
 * What went wrong.
 */
error: ErrorInfo, };

export type EphemeralEvent = {
/**
 * The session the event belongs to.
 */
session: string,
/**
 * What happened.
 */
event: Ephemeral, };

export type ErrorInfo = {
/**
 * The kind of failure.
 */
kind: ErrorKind,
/**
 * A human-readable message.
 */
message: string,
/**
 * The provider's request id, for a provider failure that has one.
 */
request_id?: string | null, };

export type ErrorKind = "invalid_command" | "unknown_session" | "unknown_approval" | "role_resolution" | "auth" | "rate_limited" | "overloaded" | "invalid_request" | "context_too_long" | "network" | "provider" | "storage" | "internal";

export type FileDiff = {
/**
 * The file's path as the tool reported it.
 */
path: string,
/**
 * The change in unified diff format.
 */
unified: string, };

export type Initialize = {
/**
 * Requested Verona protocol version.
 */
version: number,
/**
 * Optional features this client understands.
 */
capabilities?: Array<string>, };

export type Initialized = {
/**
 * Negotiated Verona protocol version.
 */
version: number,
/**
 * Optional features both peers support.
 */
capabilities: Array<string>,
/**
 * Available command method names, including the `session/` prefix.
 */
commands: Array<string>, };

export type InputPart = { "kind": "text",
/**
 * The text.
 */
text: string, } | { "kind": "attachment",
/**
 * The user's reference, for example `src/lib.rs#L2-L7`.
 */
reference: string, } | { "kind": "attachment_path",
/**
 * The path, for example `/work/notes#L12`. A relative path is
 * resolved against the environment's primary root, normally the
 * project directory.
 */
path: string,
/**
 * The lines of a text file to attach, like a `#L2-L7` selection in
 * an `attachment` reference. Absent, the whole file or directory
 * is attached.
 */
lines?: LineRange | null, } | { "kind": "image",
/**
 * The IANA media type, such as `image/png`.
 */
media_type: string,
/**
 * The image bytes, base64-encoded.
 */
data: string, };

export type InvocationOutcome = { "kind": "completed",
/**
 * Why the model stopped.
 */
stop: StopReason, } | { "kind": "interrupted" } | { "kind": "failed",
/**
 * What went wrong.
 */
error: ErrorInfo, };

export type JsonValue = number | string | boolean | Array<JsonValue> | { [key in string]: JsonValue } | null;

export type LineRange = {
/**
 * The first line, counted from 1.
 */
start: number,
/**
 * The last line, which is not before `start`.
 */
end: number, };

export type Notice = {
/**
 * How prominent it is.
 */
level: NoticeLevel,
/**
 * The text.
 */
text: string, };

export type NoticeLevel = "info" | "warning";

export type OutputPart = { "kind": "text",
/**
 * The text.
 */
text: string, } | { "kind": "reasoning",
/**
 * The readable text. Empty when the provider sent only redacted or
 * encrypted reasoning.
 */
text: string,
/**
 * Whether the provider withheld some or all of the reasoning.
 */
redacted?: boolean, } | { "kind": "tool_call",
/**
 * The provider's id for the call.
 */
call: ToolCallId,
/**
 * The tool's full name.
 */
tool: string,
/**
 * The arguments, as JSON matching the tool's input schema.
 */
arguments: JsonValue, } | { "kind": "other",
/**
 * The canonical content block type, such as `server_tool_call`.
 */
block_type: string, };

export type PendingApproval = {
/**
 * ID to pass to `session/answer_approval`.
 */
approval: ApprovalId,
/**
 * Full tool name.
 */
tool: string,
/**
 * Command or operation to be approved.
 */
summary: string,
/**
 * Why the permission matcher asked.
 */
explanation: string,
/**
 * Rule the client can choose to remember.
 */
suggested_rule?: string | null, };

export type PendingQuestion = {
/**
 * Stable operation ID for the reply.
 */
operation: string,
/**
 * Text presented to the person.
 */
question: string,
/**
 * Two to four ordered choices, numbered from one.
 */
options: Array<string>,
/**
 * Whether the client may submit a written alternative.
 */
allow_free_text: boolean, };

export type PermissionMode = "default" | "accept-edits" | "plan" | "bypass";

export type QuestionAnswer = { "kind": "option",
/**
 * One-based position in the displayed list.
 */
number: number, } | { "kind": "text",
/**
 * The person's complete answer.
 */
text: string, };

export type Questions = {
/**
 * The session to send answers to.
 */
session: string,
/**
 * Current questions. An empty array withdraws all previous ones.
 */
pending: Array<PendingQuestion>, };

export type Rejection = {
/**
 * The command.
 */
command: CommandId,
/**
 * The session the command named, if it named one.
 */
session?: string | null,
/**
 * Why the engine rejected it.
 */
error: ErrorInfo, };

export type RememberScope = "session" | "project" | "shared-project" | "user";

export type RememberedRule = {
/**
 * Where the rule is kept.
 */
scope: RememberScope,
/**
 * The allow rule, in rule syntax.
 */
rule: string, };

export type Rendering = { "kind": "text",
/**
 * The text.
 */
text: string, } | { "kind": "markdown",
/**
 * The Markdown source.
 */
text: string, } | { "kind": "diff",
/**
 * One entry per changed file, in the order the tool made them.
 */
files: Array<FileDiff>, };

export type RuleLayer = "managed" | "flags" | "session" | "local" | "personal" | "project" | "user" | "builtin";

export type SessionRef = {
/**
 * Session involved.
 */
session: string, };

export type StopReason = { "kind": "end_turn" } | { "kind": "tool_use" } | { "kind": "max_output_tokens" } | { "kind": "stop_sequence",
/**
 * The sequence, when the provider reports it.
 */
sequence?: string | null, } | { "kind": "pause" } | { "kind": "refusal" } | { "kind": "content_filter" } | { "kind": "context_window_exceeded" } | { "kind": "other",
/**
 * The provider's name for the reason.
 */
name: string, };

export type Subscribe = {
/**
 * The session in this project.
 */
session: string,
/**
 * Last durable sequence already received. Zero replays from the beginning.
 */
after?: number, };

export type ToolCallId = string;

export type ToolCallStatus = { "kind": "succeeded" } | { "kind": "failed" } | { "kind": "denied" } | { "kind": "cancelled" } | { "kind": "unknown" };

export type ToolContent = { "kind": "text",
/**
 * The text.
 */
text: string, } | { "kind": "image",
/**
 * The IANA media type, such as `image/png`.
 */
media_type: string,
/**
 * The image bytes, base64-encoded.
 */
data: string, } | { "kind": "document",
/**
 * The document's media type.
 */
media_type: string,
/**
 * The bytes of the returned document.
 */
data: string,
/**
 * The display filename.
 */
title: string, };

export type ToolOutput = {
/**
 * The model-facing content, in order.
 */
content?: Array<ToolContent>,
/**
 * A machine-readable value, matching the tool's output schema when it
 * declares one.
 */
structured?: JsonValue | null,
/**
 * A rendering for the client only, such as a diff. The model never sees
 * it.
 */
rendering?: Rendering | null, };

export type Usage = {
/**
 * Input tokens processed without the cache: neither read from it nor
 * written to it.
 */
input_tokens?: number | null,
/**
 * Generated tokens, reasoning included.
 */
output_tokens?: number | null,
/**
 * Input tokens read from the prompt cache.
 */
cache_read_tokens?: number | null,
/**
 * Input tokens written to the prompt cache.
 */
cache_write_tokens?: number | null,
/**
 * The part of `output_tokens` spent on reasoning, when reported.
 */
reasoning_tokens?: number | null, };

export type CommandMethod = "session/start_session" | "session/resume_session" | "session/send_message" | "session/invoke_command" | "session/set_control" | "session/interrupt" | "session/answer_approval" | "session/answer_question";

export type RpcId = string | number | null;

export type Request =
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "initialize"; "params": Initialize }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/subscribe"; "params": Subscribe }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/unsubscribe"; "params": SessionRef }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/start_session"; "params": { "command_id": CommandId; "controls"?: Array<Control>; "cwd"?: string | null; "type"?: never } }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/resume_session"; "params": { "command_id": CommandId; "session": string; "type"?: never } }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/send_message"; "params": { "command_id": CommandId; "content": Array<InputPart>; "session": string; "type"?: never } }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/invoke_command"; "params": { "arguments"?: Array<string>; "command_id": CommandId; "grants"?: Array<string>; "input"?: string | null; "name": string; "session": string; "type"?: never } }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/interrupt"; "params": { "command_id": CommandId; "session": string; "type"?: never } }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/answer_approval"; "params": { "answer": ApprovalAnswer; "approval": ApprovalId; "command_id": CommandId; "session": string; "type"?: never } }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/answer_question"; "params": { "answer": QuestionAnswer; "command_id": CommandId; "operation": string; "session": string; "type"?: never } }
    | { "id"?: RpcId; "jsonrpc": "2.0"; "method": "session/set_control"; "params": { "command_id": CommandId; "control": Control; "session": string; "type"?: never } };

export type Notification =
    | { "jsonrpc": "2.0"; "method": "session/event"; "params": ClientEvent }
    | { "jsonrpc": "2.0"; "method": "session/approvals"; "params": Approvals }
    | { "jsonrpc": "2.0"; "method": "session/questions"; "params": Questions }
    | { "jsonrpc": "2.0"; "method": "session/subscription_closed"; "params": SessionRef }
    | { "jsonrpc": "2.0"; "method": "session/subscription_error"; "params": { "error": ErrorInfo; "session": string } };

export type Reply =
    | { "id": RpcId; "jsonrpc": "2.0"; "result": Initialized | SessionRef; "error"?: never }
    | { "error": { "code": number; "data"?: unknown; "message": string }; "id": RpcId; "jsonrpc": "2.0"; "result"?: never };

export type Frame =
    | Request
    | Notification
    | Reply
    | [Request, ...Array<Request>]
    | [Reply, ...Array<Reply>];

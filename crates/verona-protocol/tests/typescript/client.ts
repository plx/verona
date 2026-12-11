// Type-check an ordinary client against the checked-in wire bindings (#292).
import type { ClientEvent, Frame, Request, Reply } from "../../bindings/protocol";

const session = "ses_00112233445566778899aabbccddeeff";
const initialize = { jsonrpc: "2.0", id: -1, method: "initialize", params: { version: 1 } } satisfies Request;
const subscribe = { jsonrpc: "2.0", id: 2, method: "session/subscribe", params: { session } } satisfies Request;
const command = { jsonrpc: "2.0", id: 3, method: "session/send_message", params: {
    session, command_id: "message/1", content: [{ kind: "text", text: "Review this change." }]
} } satisfies Request;
const answer = { jsonrpc: "2.0", id: 5, method: "session/answer_question", params: {
    session, command_id: "answer/1", operation: "opn_00112233445566778899aabbccddeeff",
    answer: { kind: "option", number: 2 }
} } satisfies Request;
const invoke = { jsonrpc: "2.0", id: 4, method: "session/invoke_command", params: {
    session, command_id: "invoke/1", name: "review"
} } satisfies Request;
export const batch: Frame = [initialize, subscribe, command, answer, invoke];
export const accepted: Reply = { jsonrpc: "2.0", id: 3, result: { session } };
export function cursor(event: ClientEvent): number | undefined {
    return event.delivery === "durable" ? event.seq : undefined;
}

// @ts-expect-error A message needs its own command ID.
export const missing: Frame = { jsonrpc: "2.0", method: "session/send_message", params: { session, content: [] } };
// @ts-expect-error The method names the command. The params cannot redefine it.
export const spoofed: Frame = { jsonrpc: "2.0", method: "session/start_session", params: { command_id: "x", type: "shutdown" } };
// @ts-expect-error The engine has no durable shutdown capability.
export const unavailable: Frame = { jsonrpc: "2.0", method: "session/shutdown", params: { command_id: "x" } };
// @ts-expect-error A reply has either a result or an error.
export const ambiguous: Reply = { jsonrpc: "2.0", id: 1, result: { session }, error: { code: -32602, message: "Invalid params" } };

"""Loopback-only Anthropic SSE fixture for three synthetic Harbor tasks (#299)."""

import json
import socket
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

READ = ("read", {"path": "seed.txt"})
CASES = {
    "create": (
        "Create answer.txt containing the literal text '$example'.",
        [("write", {"path": "answer.txt", "content": "$example\n"})],
        "answer.txt",
        "$example",
    ),
    "copy": (
        "Read seed.txt and copy its text to answer.txt.",
        [READ, ("write", {"path": "answer.txt", "content": "hello Verona\n"})],
        "answer.txt",
        "hello Verona",
    ),
    "revise": (
        "Read seed.txt and replace hello with welcome.",
        [
            READ,
            (
                "edit",
                {"path": "seed.txt", "old_string": "hello", "new_string": "welcome"},
            ),
        ],
        "seed.txt",
        "welcome Verona",
    ),
}


def events(step, calls):
    yield {
        "type": "message_start",
        "message": {
            "id": f"smoke{step}",
            "model": "claude-opus-5-5",
            "role": "assistant",
            "content": [],
            "usage": {"input_tokens": 8, "output_tokens": 1},
        },
    }
    if step < len(calls):
        name, args = calls[step]
        block = {"type": "tool_use", "id": f"call{step}", "name": name, "input": {}}
        delta = {"type": "input_json_delta", "partial_json": json.dumps(args)}
        stop = "tool_use"
    else:
        block = {"type": "text", "text": ""}
        delta = {"type": "text_delta", "text": "Done."}
        stop = "end_turn"
    yield {"type": "content_block_start", "index": 0, "content_block": block}
    yield {"type": "content_block_delta", "index": 0, "delta": delta}
    yield {"type": "content_block_stop", "index": 0}
    yield {
        "type": "message_delta",
        "delta": {"stop_reason": stop, "stop_sequence": None},
        "usage": {"output_tokens": 2},
    }
    yield {"type": "message_stop"}


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        instruction, calls, _, _ = CASES[sys.argv[1]]
        messages = json.dumps(request["messages"])
        if self.path != "/v1/messages" or instruction not in messages:
            self.send_error(400)
            return
        step = sum(f'"tool_use_id": "call{i}"' in messages for i in range(len(calls)))
        if step and calls[0] == READ and "hello Verona" not in messages:
            self.send_error(400)
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for event in events(step, calls):
            self.wfile.write(
                f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode()
            )


if __name__ == "__main__":
    if {name for _, name in socket.if_nameindex()} != {"lo"}:
        raise RuntimeError("fixture requires loopback-only networking")
    HTTPServer(("127.0.0.1", 8080), Handler).serve_forever()

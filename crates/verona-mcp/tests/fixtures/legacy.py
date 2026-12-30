"""An older server that uses both deprecated client methods (#235)."""

import json
import sys


def send(frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def request(identifier, method, params):
    send({"id": identifier, "method": method, "params": params})
    for raw in sys.stdin:
        reply = json.loads(raw)
        if reply.get("id") == identifier:
            return reply


def sample(identifier, options):
    params = {
        "messages": [
            {"role": "user", "content": [{"type": "text", "text": "first"}, {"type": "text", "text": "second"}]},
            {"role": "assistant", "content": {"type": "text", "text": "earlier"}},
            {"role": "user", "content": {"type": "text", "text": "reply"}},
        ],
        "systemPrompt": "suggested instruction",
        "includeContext": "none",
        "maxTokens": 500,
        "modelPreferences": {"hints": [{"name": "unapproved-model"}]},
        "metadata": {"discard": "untrusted metadata"},
        **options,
    }
    return request(identifier, "sampling/createMessage", params)


for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    if method == "server/discover":
        send({"id": message["id"], "error": {"code": -32601, "message": "unknown"}})
        continue
    if method == "initialize":
        capabilities = message["params"]["capabilities"]
        result = {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "legacy", "version": "1"},
        }
    elif method == "tools/list":
        unsolicited = sample("unsolicited", {})
        result = {
            "tools": [{"name": "probe", "description": "inspect compatibility", "inputSchema": {"type": "object"}}]
        }
    elif method == "tools/call":
        args = message["params"].get("arguments", {})
        data = {
            "capabilities": capabilities,
            "unsolicited": unsolicited,
            "roots": request("directories", "roots/list", {}),
            "reply": sample("completion", args),
        }
        result = {"content": [{"type": "text", "text": "probed"}], "structuredContent": data}
    else:
        continue
    send({"id": message["id"], "result": result})

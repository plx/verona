"""Local MCP fixture for handshake, cancellation and restart tests (#206)."""

import json
import os
import sys
from pathlib import Path

era = sys.argv[1]
# How many tools to list besides the four below (#1328).
extra = int(sys.argv[2]) if len(sys.argv) > 2 else 0
calls = Path("methods")
subscription = None
with Path("starts").open("a", encoding="utf-8") as output:
    print(os.getpid(), file=output)


def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def tool(name):
    entry = {"name": name, "inputSchema": {"type": "object"}, "description": name}
    if name == "echo":
        entry["annotations"] = {
            "readOnlyHint": True, "destructiveHint": False,
            "idempotentHint": True, "openWorldHint": False,
        }
    return entry


for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    with calls.open("a", encoding="utf-8") as output:
        print(method, file=output)
    if method == "server/discover":
        if era == "silent":
            continue
        if era == "legacy":
            send({"id": request["id"], "error": {"code": -32601, "message": "unknown method"}})
            continue
        result = {
            "resultType": "complete",
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {"listChanged": era == "subscribe"}},
            "ttlMs": 0,
            "cacheScope": "private",
        }
    elif method == "initialize":
        result = {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": True}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }
    elif method == "subscriptions/listen":
        subscription = request["id"]
        send({
            "method": "notifications/subscriptions/acknowledged",
            "params": {
                "_meta": {"io.modelcontextprotocol/subscriptionId": subscription},
                "notifications": {"toolsListChanged": True},
            },
        })
        continue
    elif method == "tools/list":
        if request.get("params", {}).get("cursor") == "second":
            tools = [tool("change"), tool("hold"), tool("crash")]
            result = {"tools": tools + [tool(f"n{index:03}") for index in range(extra)]}
        else:
            result = {"tools": [tool("echo")], "nextCursor": "second"}
    elif method == "tools/call":
        name = request["params"]["name"]
        if name == "crash":
            with Path("crashes").open("a", encoding="utf-8") as output:
                print(request["id"], file=output)
            sys.exit(0)
        if name == "hold":
            Path("waiting").write_text(str(request["id"]), encoding="utf-8")
            continue
        if name == "change":
            notification = {"method": "notifications/tools/list_changed"}
            if subscription is not None:
                notification["params"] = {"_meta": {"io.modelcontextprotocol/subscriptionId": subscription}}
            send(notification)
        result = {
            "content": [{"type": "text", "text": "from fixture"}],
            "structuredContent": request["params"]["arguments"],
        }
    elif method == "notifications/cancelled":
        Path("cancelled").write_text(str(request["params"]["requestId"]), encoding="utf-8")
        continue
    elif method == "ping":
        result = {}
    else:
        continue
    send({"id": request["id"], "result": result})

"""MCP continuation and cancellation fixture (#247)."""

import json
import sys
from pathlib import Path

mode = sys.argv[1]
trace = Path("elicitation.jsonl")


def form(name, field):
    return {
        "method": "elicitation/create",
        "params": {
            "message": "Fixture asks for " + name,
            "requestedSchema": {
                "type": "object",
                "properties": {name: field},
                "required": [name],
            },
        },
    }


def call(params):
    first = form("city", {"type": "string", "minLength": 2})
    second = form("send", {"type": "boolean"})
    need = {"resultType": "input_required"}
    answers = params.get("inputResponses", {})
    if mode == "loop":
        return {**need, "requestState": "unreadable"}
    if mode == "url":
        return {
            **need,
            "inputRequests": {
                "a": first,
                "b": {
                    "method": "elicitation/create",
                    "params": {"mode": "url", "message": "Unsupported", "url": "https://example.org/"},
                },
            },
        }
    if mode == "roots":
        return {**need, "inputRequests": {"x": {"method": "roots/list", "params": {}}}}
    if mode == "many":
        return {**need, "inputRequests": {str(i): first for i in range(17)}}
    if mode == "parallel":
        name = params["arguments"]["name"]
        if not answers:
            return {**need, "requestState": name, "inputRequests": {"same-id": first}}
        assert params["requestState"] == name
        assert answers["same-id"]["content"]["city"] == name
    elif mode == "batch":
        if not answers:
            return {**need, "inputRequests": {"first": first, "second": second}}
    elif params.get("requestState") == "later":
        assert not answers
    elif "choice" in answers:
        assert "requestState" not in params
        return {**need, "requestState": "later"}
    elif "place" in answers:
        assert params["requestState"] == "opaque\n{}\u2603"
        return {**need, "inputRequests": {"choice": second}}
    else:
        return {**need, "requestState": "opaque\n{}\u2603", "inputRequests": {"place": first}}
    return {"resultType": "complete", "content": [{"type": "text", "text": "form finished"}]}


for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    params = request.get("params", {})
    if method == "server/discover":
        result = {
            "resultType": "complete",
            "supportedVersions": ["2026-07-28"],
            "capabilities": {"tools": {}},
            "ttlMs": 0,
            "cacheScope": "private",
        }
    elif method == "initialize":
        assert "elicitation" not in params["capabilities"]
        result = {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }
    elif method == "tools/list":
        result = {"tools": [{"name": "confirm", "description": "Confirm a choice", "inputSchema": {"type": "object"}}]}
    elif method == "tools/call":
        with trace.open("a", encoding="utf-8") as output:
            print(json.dumps(request), file=output)
        if mode == "hold":
            continue
        result = call(params)
    elif method == "notifications/cancelled":
        Path("cancelled").write_text(str(params["requestId"]), encoding="utf-8")
        continue
    else:
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)

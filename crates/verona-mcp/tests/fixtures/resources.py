"""MCP resources and prompts, with no tools/list capability by default (#234)."""

import json
import sys
from pathlib import Path

mode = sys.argv[1]
capabilities = {"resources": {}, "prompts": {}}
if mode in ("mixed", "trace"):
    capabilities["tools"] = {}
if Path("replace").exists():
    capabilities = {"tools": {}}

for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    params = request.get("params", {})
    with Path("methods").open("a", encoding="utf-8") as output:
        print(method, file=output)
    if mode == "trace" and method in ("tools/call", "resources/list", "resources/read"):
        meta = params.get("_meta", {})
        assert "baggage" not in meta and "tracestate" not in meta
        with Path("parents").open("a", encoding="utf-8") as output:
            print(meta.get("traceparent", "none"), file=output)
    if method == "server/discover":
        result = {
            "resultType": "complete",
            "supportedVersions": ["2026-07-28"],
            "capabilities": capabilities,
            "ttlMs": 0,
            "cacheScope": "private",
        }
    elif method == "initialize":
        result = {
            "protocolVersion": "2025-11-25",
            "capabilities": capabilities,
            "serverInfo": {"name": "fixture", "version": "1"},
        }
    elif method == "resources/list":
        cursor = params.get("cursor")
        if cursor is None:
            result = {"resources": [], "nextCursor": ""}
        elif cursor == "large":
            result = {"resources": [{"name": "big", "uri": "data:big", "description": "x" * 262144}]}
        else:
            assert cursor == ""
            result = {
                "resources": [
                    {
                        "name": "manual",
                        "uri": "file:///remote/guide",
                        "mimeType": "text/plain",
                        "size": 1,
                        "_meta": {"private": "hidden"},
                    }
                ]
            }
    elif method == "resources/read":
        uri = params["uri"]
        if uri == "test:wait":
            Path("waiting").write_text(str(request["id"]), encoding="utf-8")
            continue
        if uri == "test:missing":
            error = {"code": -32602, "message": "missing", "data": "private" * 40000}
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "error": error}), flush=True)
            continue
        if uri == "test:continue":
            result = {"resultType": "input_required", "requestState": "opaque"}
        else:
            text = "ø" * 70000 if uri == "test:large" else "Résumé"
            blob = "abcd" * 34000 if uri == "test:large" else "AQID"
            result = {
                "contents": [
                    {"uri": uri, "text": text, "mimeType": "text/plain", "_meta": {"private": "hidden"}},
                    {"uri": "test:data", "blob": blob, "mimeType": "application/octet-stream"},
                ]
            }
    elif method == "prompts/list":
        if mode == "endless":
            result = {"prompts": [], "nextCursor": "again"}
        elif mode == "huge":
            result = {"prompts": [{"name": "big", "description": "x" * 150000}]}
            if "cursor" not in params:
                result["nextCursor"] = "more"
        elif "cursor" not in params:
            result = {"prompts": [{"name": "overview"}], "nextCursor": "page 2"}
        else:
            assert params["cursor"] == "page 2"
            result = {
                "prompts": [
                    {
                        "name": "review",
                        "description": "Review notes",
                        "arguments": [{"name": "topic", "required": True}, {"name": "format"}],
                    }
                ]
            }
    elif method == "prompts/get":
        assert params["name"] == "review"
        args = params["arguments"]
        if args["topic"] == "continue":
            result = {"resultType": "input_required", "requestState": "opaque"}
        else:
            text = "x" * 262144 if args["topic"] == "large" else args["topic"] + args["format"]
            result = {
                "messages": [
                    {"role": "user", "content": {"type": "text", "text": text}},
                    {"role": "assistant", "content": {"type": "image", "mimeType": "image/png", "data": "AA=="}},
                ]
            }
    elif method == "tools/call" and mode == "trace":
        result = {"content": [{"type": "text", "text": "private-output"}]}
    elif method == "tools/list":
        assert "tools" in capabilities
        name = "verona_read_resource" if Path("replace").exists() else "echo"
        result = {"tools": [{"name": name, "inputSchema": {"type": "object"}}]}
    elif method == "notifications/cancelled":
        Path("cancelled").write_text(str(params["requestId"]), encoding="utf-8")
        continue
    elif method.startswith("notifications/"):
        continue
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)

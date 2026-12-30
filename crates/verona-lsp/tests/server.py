"""Deterministic stdio peer for the LSP client integration tests (#148)."""

import json
import os
import sys
import time


def spelled(uri):
    """Write a URI as `--spell=FROM:TO` says, since servers encode different characters (#1433)."""
    for argument in sys.argv:
        if argument.startswith("--spell="):
            uri = uri.replace(*argument.removeprefix("--spell=").split(":"))
    return uri


def send(**message):
    if message.get("method") == "textDocument/publishDiagnostics":
        message["params"]["uri"] = spelled(message["params"]["uri"])
    body = json.dumps({"jsonrpc": "2.0", **message}, ensure_ascii=False).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
    sys.stdout.buffer.flush()


def receive():
    headers = {}
    for line in sys.stdin.buffer:
        if line == b"\r\n":
            break
        key, value = line.split(b":", 1)
        headers[key.lower()] = value.strip()
    else:
        return None
    return json.loads(sys.stdin.buffer.read(int(headers[b"content-length"])))


responses = {}
notifications = []
cancelled = []
waiting = []
init = None
while (msg := receive()) is not None:
    method = msg.get("method")
    ident = msg.get("id")
    params = msg.get("params")
    if method is None:
        responses[ident] = msg
        if init is not None and all(key in responses for key in ("settings", "folders", "unknown")):
            send(id=init, result={"capabilities": {"textDocumentSync": 2}})
            init = None
    elif method == "initialize" and "--exit-on-initialize" in sys.argv:
        break
    elif method == "initialize":
        init = ident
        send(
            id="settings",
            method="workspace/configuration",
            params={
                "items": [
                    {
                        "section": "editor.theme",
                        "scopeUri": "1:private" if "--bad-uris" in sys.argv else "file:///workspace/[a]|b",
                    },
                    {"section": "missing"},
                ]
            },
        )
        send(id="folders", method="workspace/workspaceFolders")
        send(id="unknown", method="verona/unknown", params={})
    elif "--never-publish" in sys.argv and method in ("textDocument/didOpen", "textDocument/didChange"):
        # Accept the document without ever publishing its diagnostics.
        notifications.append([method, params])
    elif "--eof-diagnostic" in sys.argv and method == "textDocument/didOpen":
        doc = params["textDocument"]
        # LSP recognizes only CR, LF and CRLF. Keep the final line even when empty.
        lines = doc["text"].replace("\r\n", "\n").replace("\r", "\n").split("\n")
        end = {"line": len(lines) - 1, "character": len(lines[-1].encode("utf-16-le")) // 2}
        point = {"range": {"start": end, "end": end}, "message": "at EOF", "severity": 1}
        send(
            method="textDocument/publishDiagnostics",
            params={"uri": doc["uri"], "version": doc["version"], "diagnostics": [point]},
        )
    elif "--edit-diagnostics" in sys.argv and method in ("textDocument/didOpen", "textDocument/didChange"):
        doc = params["textDocument"]
        text = doc.get("text") if method.endswith("didOpen") else params["contentChanges"][-1]["text"]
        errors = [
            {
                "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 1}},
                "severity": 1,
                "source": "fixture",
                "message": "type mismatch in edited file",
                # A URI may not hold these characters here either (#1433, #1448).
                # With `--bad-uris` it is no URI even when they are encoded.
                "codeDescription": {
                    "href": "1:private" if "--bad-uris" in sys.argv else "https://example.org/rules/[type] ø^{}#a|b"
                },
            }
            for line, source in enumerate(text.splitlines())
            if "bad_type" in source
        ]
        send(
            method="textDocument/publishDiagnostics",
            params={"uri": doc["uri"], "version": doc["version"], "diagnostics": errors},
        )
    elif method == "textDocument/didOpen":
        doc = params["textDocument"]
        notifications.append([method, doc])
        if doc["uri"].endswith("/reopen") and doc["text"] == "changed":
            # A publication for the previous open arrives after the new open.
            send(method="textDocument/publishDiagnostics", params={"uri": doc["uri"], "version": 1, "diagnostics": []})
            continue
        send(id="work", method="window/workDoneProgress/create", params={"token": "index"})
        send(method="$/progress", params={"token": "index", "value": {"kind": "begin", "title": "Indexing"}})
        version = {} if doc["uri"].endswith("/unversioned") else {"version": doc["version"]}
        send(method="textDocument/publishDiagnostics", params={"uri": doc["uri"], **version, "diagnostics": []})
    elif method == "textDocument/didChange":
        notifications.append([method, params])
        doc = params["textDocument"]
        if doc["uri"].endswith("/unversioned"):
            send(method="textDocument/publishDiagnostics", params={"uri": doc["uri"], "diagnostics": []})
            continue
        send(method="textDocument/publishDiagnostics", params={**doc, "diagnostics": []})
        send(method="textDocument/publishDiagnostics", params={**doc, "version": doc["version"] - 1, "diagnostics": []})
    elif method == "textDocument/didClose":
        uri = params["textDocument"]["uri"]
        if uri.endswith("/reopen"):
            send(method="textDocument/publishDiagnostics", params={"uri": uri, "version": 1, "diagnostics": []})
    elif method == "test/probe":
        if params == "finish":
            send(method="$/progress", params={"token": "index", "value": {"kind": "end"}})
        if params == "disconnect":
            break
        if params == "hold":
            continue
        if params == "bad header":
            sys.stdout.buffer.write(b"Content-Length 2\r\n\r\n{}")
            sys.stdout.buffer.flush()
            continue
        if params == "not json":
            sys.stdout.buffer.write(b"Content-Length: 1\r\n\r\n{")
            sys.stdout.buffer.flush()
            continue
        if params == "bad error":
            # An error must be an object.
            send(id=ident, error="refused at file:///workspace/private")
            continue
        if params == "no payload":
            send(id=ident)
            continue
        if params == "bad id":
            send(id="other", result=None)
            continue
        if isinstance(params, dict):
            # Send this message, then answer.
            send(**params)
        if params == "close input":
            # Stop reading but keep the output open until the client kills this process.
            os.close(sys.stdin.fileno())
            send(id=ident, result=None)
            time.sleep(60)
            break
        if isinstance(params, list):
            waiting.append((ident, params))
            if len(waiting) == 2:
                for request_id, payload in reversed(waiting):
                    send(id=request_id, result=payload)
                waiting.clear()
            continue
        send(id=ident, result={"responses": responses, "events": notifications, "cancelled": cancelled})
    elif method == "$/cancelRequest":
        cancelled.append(params["id"])
        send(id=params["id"], result="late")
    elif method == "shutdown":
        send(id=ident, result=None)
    elif method == "exit":
        break
    else:
        notifications.append([method, params])

"""Deterministic managed peer for the symbol tool tests (#213)."""

import json
import pathlib
import sys


def spelled(uri):
    """Write a URI as `--spell=FROM:TO` says, since servers encode different characters (#1433)."""
    for argument in sys.argv:
        if argument.startswith("--spell="):
            uri = uri.replace(*argument.removeprefix("--spell=").split(":"))
    return uri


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


def write(**fields):
    data = json.dumps({"jsonrpc": "2.0", **fields}).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
    sys.stdout.buffer.flush()


def send(result):
    write(id=msg["id"], result=result)


def diagnostic(label, line, start, end):
    return {
        "message": label,
        "range": {
            "start": {"line": line, "character": start},
            "end": {"line": line, "character": end},
        },
    }


def span(line, column):
    return {
        "start": {"line": line, "character": column},
        "end": {"line": line, "character": column + 5},
    }


def location(uri, line, column=0):
    return {"uri": uri, "range": span(line, column)}


if "--record" in sys.argv:
    pathlib.Path("server-started").touch()
selection = span(0, 7)
symbol = {"name": "greet", "kind": 12, "range": span(0, 0), "selectionRange": selection}
while (msg := receive()) is not None:
    method = msg.get("method")
    params = msg.get("params")
    if f"--exit={method}" in sys.argv:
        break
    if f"--reject={method}" in sys.argv:
        write(id=msg["id"], error={"code": -32601, "message": "private server text"})
        continue
    if method == "initialize":
        assert params["capabilities"]["textDocument"]["documentSymbol"]["hierarchicalDocumentSymbolSupport"]
        send({"capabilities": {"textDocumentSync": 2, "documentSymbolProvider": True}})
    elif method == "textDocument/didOpen":
        doc = params["textDocument"]
        uri = spelled(doc["uri"])
        sibling = doc["uri"].rsplit("/", 1)[0]
        other = spelled(f"{sibling}/other.sym")
        blocked = spelled(f"{sibling}/denied.sym")
        item = {**symbol, "uri": uri, "data": "keep-opaque"}
        assert doc["text"].startswith("🚩 def greet")
    elif method == "textDocument/documentSymbol":
        if "--diagnostics" in sys.argv or "--eof" in sys.argv:
            if "--eof" in sys.argv:
                selection = {"start": {"line": 3, "character": 3}, "end": {"line": 3, "character": 9}}
                expected = [diagnostic("inside", 3, 5, 8)]
                published = expected + [diagnostic("point at EOF", 3, 9, 9)]
            else:
                expected = [
                    diagnostic("point at start", 0, 7, 7),
                    diagnostic("interior", 0, 8, 10),
                    diagnostic("point inside", 0, 10, 10),
                    diagnostic("overlap", 0, 11, 13),
                ]
                published = [
                    diagnostic("left", 0, 2, 7),
                    *expected,
                    diagnostic("right", 0, 12, 13),
                    diagnostic("point at end", 0, 12, 12),
                ]
            # Publish before answering the outline request so the client has
            # the diagnostics when it builds the code-action context.
            write(
                method="textDocument/publishDiagnostics",
                params={"uri": uri, "version": doc["version"], "diagnostics": published},
            )
        if "--flat" in sys.argv:
            send(
                [
                    {"name": "greet", "kind": 12, "location": location(uri, 0, 7)},
                    {"name": "elsewhere", "kind": 12, "location": location(other, 2)},
                ]
            )
            continue
        send([] if "--eof" in sys.argv else [{**symbol, "name": "outer", "children": [symbol]}])
    elif method == "workspace/symbol":
        assert params["query"] == "greet"
        send(
            [
                {"name": "greet", "kind": 12, "location": location(uri, 0, 7)},
                {"name": "hidden", "kind": 12, "location": location(blocked, 0)},
            ]
        )
    elif method == "textDocument/definition":
        assert params["position"] == selection["start"]
        send([{"targetUri": uri, "targetRange": selection, "targetSelectionRange": selection}])
    elif method == "textDocument/references":
        assert params["position"] == selection["start"]
        assert params["context"]["includeDeclaration"] is True
        send(
            [
                location(uri, 0, 7),
                location(uri, 1),
                location(other, 2),
                location(blocked, 3),
                location("file:///outside.sym", 4),
                location("https://example.org/invalid", 5),
            ]
        )
    elif method == "textDocument/hover":
        if params["position"]["line"] == 1:
            send({"contents": "second occurrence"})
        elif "--hold" in sys.argv:
            pathlib.Path("request-seen").touch()
        else:
            send({"contents": {"kind": "markdown", "value": "A greeting."}})
    elif method == "textDocument/prepareCallHierarchy":
        target = spelled(f"{sibling}/prepared.sym") if "--redirect-caller" in sys.argv else uri
        send([{**item, "uri": blocked if "--deny-caller" in sys.argv else target}])
    elif method in ("callHierarchy/incomingCalls", "callHierarchy/outgoingCalls"):
        assert params["item"]["data"] == "keep-opaque"
        edge = "from" if method.endswith("incomingCalls") else "to"
        site = span(2 if edge == "from" else 1, 0)
        sites = [site] * (201 if "--many-sites" in sys.argv else 1)
        send(
            [
                {edge: {**item, "name": edge, "uri": other}, "fromRanges": sites},
                {edge: {**item, "name": "hidden", "uri": blocked}, "fromRanges": [site]},
            ]
        )
    elif method == "textDocument/rename":
        target = blocked if params["newName"] == "forbidden" else other
        send(
            {
                "changes": {
                    uri: [{"range": selection, "newText": params["newName"]}],
                    target: [{"range": span(2, 0), "newText": params["newName"]}],
                }
            }
        )
    elif method == "textDocument/codeAction":
        assert params["range"] == selection
        if "--diagnostics" in sys.argv or "--eof" in sys.argv:
            assert params["context"] == {"diagnostics": expected, "triggerKind": 1}, params["context"]
        send(
            [
                {
                    "title": "Rename",
                    "kind": "refactor",
                    "edit": {
                        "documentChanges": [
                            {
                                "textDocument": {"uri": uri, "version": None},
                                "edits": [{"range": selection, "newText": "welcome"}],
                            }
                        ]
                    },
                },
                {"title": "Run a command", "command": "never.execute", "arguments": ["hidden-argument"]},
            ]
        )
    elif method == "textDocument/formatting":
        send([{"range": span(1, 0), "newText": "    greet"}])
    elif method == "$/cancelRequest":
        pathlib.Path("request-cancelled").touch()
    elif method == "shutdown":
        send(None)
    elif method == "exit":
        break
    elif "id" in msg:
        raise AssertionError(method)

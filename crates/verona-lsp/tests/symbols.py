"""Deterministic managed peer for the symbol tool tests (#213)."""

import json
import pathlib
import sys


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


def send(result):
    data = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}).encode()
    sys.stdout.buffer.write(f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
    sys.stdout.buffer.flush()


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
    if method == "initialize":
        assert params["capabilities"]["textDocument"]["documentSymbol"]["hierarchicalDocumentSymbolSupport"]
        send({"capabilities": {"textDocumentSync": 2, "documentSymbolProvider": True}})
    elif method == "textDocument/didOpen":
        doc = params["textDocument"]
        uri = doc["uri"]
        sibling = uri.rsplit("/", 1)[0]
        other = f"{sibling}/other.sym"
        blocked = f"{sibling}/denied.sym"
        item = {**symbol, "uri": uri, "data": "keep-opaque"}
        assert doc["text"].startswith("🚩 def greet")
    elif method == "textDocument/documentSymbol":
        send([{**symbol, "name": "outer", "children": [symbol]}])
    elif method == "workspace/symbol":
        assert params["query"] == "greet"
        send([{"name": "greet", "kind": 12, "location": location(uri, 0, 7)},
              {"name": "hidden", "kind": 12, "location": location(blocked, 0)}])
    elif method == "textDocument/definition":
        assert params["position"] == selection["start"]
        send([{"targetUri": uri, "targetRange": selection, "targetSelectionRange": selection}])
    elif method == "textDocument/references":
        assert params["position"] == selection["start"]
        assert params["context"]["includeDeclaration"] is True
        send([location(uri, 0, 7), location(uri, 1), location(other, 2), location(blocked, 3),
              location("file:///outside.sym", 4), location("https://example.org/invalid", 5)])
    elif method == "textDocument/hover":
        if params["position"]["line"] == 1:
            send({"contents": "second occurrence"})
        elif "--hold" in sys.argv:
            pathlib.Path("request-seen").touch()
        else:
            send({"contents": {"kind": "markdown", "value": "A greeting."}})
    elif method == "textDocument/prepareCallHierarchy":
        target = f"{sibling}/prepared.sym" if "--redirect-caller" in sys.argv else uri
        send([{**item, "uri": blocked if "--deny-caller" in sys.argv else target}])
    elif method in ("callHierarchy/incomingCalls", "callHierarchy/outgoingCalls"):
        assert params["item"]["data"] == "keep-opaque"
        edge = "from" if method.endswith("incomingCalls") else "to"
        site = span(2 if edge == "from" else 1, 0)
        sites = [site] * (201 if "--many-sites" in sys.argv else 1)
        send([{edge: {**item, "name": edge, "uri": other}, "fromRanges": sites},
              {edge: {**item, "name": "hidden", "uri": blocked}, "fromRanges": [site]}])
    elif method == "textDocument/rename":
        target = blocked if params["newName"] == "forbidden" else other
        send({"changes": {uri: [{"range": selection, "newText": params["newName"]}],
                           target: [{"range": span(2, 0), "newText": params["newName"]}]}})
    elif method == "textDocument/codeAction":
        assert params["range"] == selection
        send([{"title": "Rename", "kind": "refactor", "edit": {"documentChanges": [
            {"textDocument": {"uri": uri, "version": None},
             "edits": [{"range": selection, "newText": "welcome"}]}]}},
              {"title": "Run a command", "command": "never.execute", "arguments": ["hidden-argument"]}])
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

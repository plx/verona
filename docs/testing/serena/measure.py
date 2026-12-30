"""Measure a fixed symbol task set through Verona and local stdio Serena (#250).

Only the synthetic pricing fixture is sent to a language server. The model
endpoint is a loopback script, with one tool call per fresh CLI session.
"""

import argparse
import json
import os
import re
import statistics
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import tomllib

SOURCE = Path(__file__).with_name("pricing.cpp")
NAMES = ("get_symbols_overview", "find_symbol", "find_referencing_symbols")
PREFIX = "mcp__serena__"
TASKS = (
    ("outline", "List the functions in pricing.cpp.", "read", {}, {"depth": 1}),
    (
        "body",
        "Show the body of shipping::cents in pricing.cpp.",
        "grep",
        {"pattern": r"^int cents\(", "output_mode": "content"},
        {"name_path_pattern": "shipping/cents", "include_body": True},
    ),
    (
        "refs",
        "Find callers of shipping::cents in pricing.cpp.",
        "grep",
        {"pattern": r"\bcents\b", "output_mode": "content"},
        {"name_path": "shipping/cents"},
    ),
)


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def byte_count(value):
    return len(compact(value).encode("utf-8"))


def config(serena, project):
    sample = SOURCE.with_name("config.toml").read_text()
    sample = sample.replace('"/absolute/path/to/env/bin/serena"', compact(str(serena)))
    sample = sample.replace('"/absolute/path/to/project"', compact(str(project)))
    server = tomllib.loads(sample)["mcp"]["servers"]["serena"]
    if server["command"] != str(serena) or str(project) not in server["args"]:
        raise RuntimeError("the recipe must point only to the private sample")
    # These grants belong only to the temporary host and synthetic checkout.
    rules = "".join(f'[[permissions.rules]]\neffect="allow"\ntool={{name="{PREFIX}{name}"}}\n' for name in NAMES)
    return sample + "\n" + rules


def response(call, model):
    if call:
        name, args = call
        block = {"type": "tool_use", "name": name, "id": "sample", "input": {}}
        delta = {"type": "input_json_delta", "partial_json": compact(args)}
    else:
        block = {"type": "text", "text": ""}
        delta = {"type": "text_delta", "text": "Complete."}
    # Synthetic usage fields satisfy the wire contract. They are never scored.
    events = [
        {
            "type": "message_start",
            "message": {
                "id": "call" if call else "done",
                "model": model,
                "role": "assistant",
                "content": [],
                "usage": {"input_tokens": 8, "output_tokens": 1},
            },
        },
        {"type": "content_block_start", "index": 0, "content_block": block},
        {"type": "content_block_delta", "index": 0, "delta": delta},
        {"type": "content_block_stop", "index": 0},
        {
            "type": "message_delta",
            "delta": {"stop_reason": "tool_use" if call else "end_turn", "stop_sequence": None},
            "usage": {"output_tokens": 2},
        },
        {"type": "message_stop"},
    ]
    return "".join(f"event: {e['type']}\ndata: {compact(e)}\n\n" for e in events).encode()


def check_evidence(task, enabled, text):
    required = {
        "outline": ["shipping", "cents", "quote", "rush", "rewards", "credit", "main"],
        "body": ["return grams * 3 + 5;"],
        "refs": ["int quote(int grams)", "return cents(grams);"],
    }[task]
    if any(part not in text for part in required):
        raise RuntimeError(f"{task} missed expected evidence")
    if task != "outline" and ("points * 10" in text) == enabled:
        raise RuntimeError(f"{task} did not show the expected namesake behavior")
    if task == "refs":
        for distractor in ("Historical comment", 'unit = "cents"', "return cents(points)"):
            if (distractor in text) == enabled:
                raise RuntimeError("unexpected reference distractors")
        if enabled and not re.search(r">\s*2:int quote\(int grams\)", text):
            raise RuntimeError("expected the actual reference in quote")


def trial(binary, project, env, index, enabled):
    task, prompt, builtin, local_args, server_args = TASKS[index]
    if enabled:
        call = (PREFIX + NAMES[index], {"relative_path": SOURCE.name, **server_args})
    else:
        call = (builtin, {"path": SOURCE.name, **local_args})
    requests = []

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            if self.path != "/v1/messages" or len(requests) >= 2:
                self.send_error(400)
                return
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(request)
            data = response(call if len(requests) == 1 else None, request["model"])
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as endpoint:
        thread = threading.Thread(target=endpoint.serve_forever, daemon=True)
        thread.start()
        try:
            start = time.monotonic()
            result = subprocess.run(
                [binary, "run", "-o", "json", prompt],
                cwd=project,
                env=dict(
                    env,
                    ANTHROPIC_API_KEY="local-fixture-only",
                    ANTHROPIC_BASE_URL=f"http://127.0.0.1:{endpoint.server_port}",
                ),
                stdout=subprocess.PIPE,
                check=True,
                timeout=180,
            )
            elapsed = time.monotonic() - start
        finally:
            endpoint.shutdown()
            thread.join()
    if json.loads(result.stdout)["status"] != "completed" or len(requests) != 2:
        raise RuntimeError(f"{task} did not complete in two requests")
    tools = requests[0]["tools"]
    if requests[1].get("tools") != tools:
        raise RuntimeError("the declared tools changed during the session")
    names = {tool["name"] for tool in tools if tool.get("name", "").startswith("mcp__")}
    expected = {PREFIX + name for name in NAMES} if enabled else set()
    if names != expected:
        raise RuntimeError(f"unexpected MCP declarations {names}")
    receipt = requests[1]["messages"][-1]["content"][0]
    if receipt.get("type") != "tool_result" or receipt.get("tool_use_id") != "sample" or receipt.get("is_error"):
        raise RuntimeError(f"tool failed for {task}")
    content = receipt["content"]
    if "Untrusted tool output" not in content[0]["text"]:
        raise RuntimeError("missing authority notice")
    notice = f"Untrusted MCP result from server serena, tool {NAMES[index]}"
    if enabled and notice not in content[1]["text"]:
        raise RuntimeError("missing MCP provenance")
    check_evidence(task, enabled, content[-1]["text"])
    return {"declarations": byte_count(tools), "content": byte_count(content), "seconds": round(elapsed, 3)}


def measure(binary, serena, repeats, root):
    project = root / "fixture"
    project.mkdir()
    (project / SOURCE.name).write_bytes(SOURCE.read_bytes())
    home = root / "home"
    home.mkdir()
    cfg = root / "verona" / "config" / "config.toml"
    cfg.parent.mkdir(parents=True)
    env = {
        "PATH": os.pathsep.join([str(serena.parent), "/usr/bin", "/bin", "/usr/local/bin"]),
        "HOME": str(home),
        "SERENA_HOME": str(home / ".serena"),
        "VERONA_HOME": str(cfg.parents[1]),
        "TMPDIR": str(root),
        "LANG": "en_US.UTF-8",
        "NO_PROXY": "127.0.0.1,localhost",
    }
    subprocess.run(
        [serena, "project", "create", "--language", "cpp", "--name", "verona-sample", project],
        cwd=project,
        env=env,
        check=True,
        timeout=120,
        stdout=subprocess.DEVNULL,
    )
    settings = project / ".serena" / "project.yml"
    original = settings.read_text()
    if original.count("\nread_only: false") != 1:
        raise RuntimeError("expected the Serena 2.1.0 project template")
    settings.write_text(original.replace("\nread_only: false", "\nread_only: true"))
    samples = {}
    for run in range(repeats):
        for index, (task, *_) in enumerate(TASKS):
            for enabled in [True, False] if run % 2 else [False, True]:
                cfg.write_text(config(serena, project) if enabled else "")
                key = f"{task}/{'serena' if enabled else 'builtin'}"
                point = trial(binary, project, env, index, enabled)
                samples.setdefault(key, []).append(point)
                print(key, compact(point), flush=True)
    if (project / SOURCE.name).read_bytes() != SOURCE.read_bytes():
        raise RuntimeError("the synthetic source changed")
    for key, values in sorted(samples.items()):
        for field in ("declarations", "content"):
            if len({v[field] for v in values}) != 1:
                raise RuntimeError(f"unstable {field} in {key}")
        print("median", key, compact({field: statistics.median(v[field] for v in values) for field in values[0]}))


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--verona", required=True, type=Path)
    parser.add_argument("--serena", required=True, type=Path)
    parser.add_argument("--repeats", type=int, default=3)
    options = parser.parse_args()
    if options.repeats < 1:
        parser.error("--repeats must be positive")
    with tempfile.TemporaryDirectory(prefix="verona-serena-") as directory:
        measure(
            options.verona.resolve(strict=True),
            options.serena.resolve(strict=True),
            options.repeats,
            Path(directory).resolve(),
        )

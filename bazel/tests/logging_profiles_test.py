"""Run the CLI that each build makes and check what its log discloses (#1075).

Only a development build with the `dev-disclosure` feature and the opt-in may
show a private value. //bazel/tests:shipped_features_test checks the features
of the crates in the shipped binary.
"""

import errno
import http.server
import json
import os
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

MODEL = "gpt-4.1"
QUESTION = "fixture-question"
KEY = "local-openai-only"
ANSWER = "Done."
WARNING = "Private logging is enabled. All observers can see private values."


class Provider(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        authorized = self.headers.get("Authorization") == f"Bearer {KEY}"
        self.server.requests.append((self.path, authorized, QUESTION in json.dumps(request["input"])))
        response = {"id": "resp_fixture", "object": "response", "model": MODEL}
        message = {
            "type": "message",
            "id": "msg_fixture",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": ANSWER, "annotations": []}],
        }
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for index, (state, output) in enumerate([("created", []), ("completed", [message])]):
            status = "in_progress" if index == 0 else "completed"
            event = {
                "type": f"response.{state}",
                "sequence_number": index,
                "response": dict(response, status=status, output=output),
            }
            self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())


def run_cli(binary, project, env):
    # Only stderr is a terminal. Drain it concurrently to avoid blocking
    # the child on a full terminal buffer. Linux reports EIO at EOF.
    reader, writer = os.openpty()
    chunks = []
    errors = []

    def drain():
        try:
            while data := os.read(reader, 4096):
                chunks.append(data)
        except OSError as exc:
            if exc.errno != errno.EIO:
                errors.append(exc)
        finally:
            os.close(reader)

    thread = threading.Thread(target=drain, daemon=True)
    thread.start()
    try:
        result = subprocess.run(
            [binary, "run", "--model", MODEL, QUESTION, "--log-format", "json", "--log-level", "warn"],
            env=env,
            cwd=project,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=writer,
            timeout=60,
            check=False,
        )
    finally:
        os.close(writer)
        thread.join(timeout=5)
    if thread.is_alive() or errors:
        raise RuntimeError(f"could not read the CLI terminal: {errors}")
    if result.returncode or result.stdout != (ANSWER + "\n").encode():
        raise ValueError(f"expected only the fixture answer on stdout, exit {result.returncode}")
    return b"".join(chunks)


def check_warning(stderr, path, disclose):
    records = [json.loads(line) for line in stderr.splitlines()]
    decoded = json.dumps(records)
    if disclose:
        if not records or records[0].get("level") != "WARN" or records[0].get("fields") != {"message": WARNING}:
            raise ValueError("missing the initial private logging warning")
        records.pop(0)
    if len(records) != 1 or records[0].get("target") != "verona::run::profiles":
        raise ValueError("expected exactly one child profile warning on stderr")
    fields = {
        "message": "skipping invalid child agent profile; run `verona doctor` for details",
        "path": str(path) if disclose else "[REDACTED]",
        "source": "Native",
        "field": "Description",
        "failure": "Invalid",
    }
    if records[0].get("level") != "WARN" or records[0].get("fields") != fields:
        raise ValueError(f"unexpected profile warning fields in run/profiles.rs, disclose={disclose}")
    if decoded.count(path.name) != int(disclose) or any(value in decoded for value in [KEY, QUESTION, ANSWER]):
        raise ValueError("fixture data appeared outside the permitted diagnostic field")


def probe(binary, *, opt_in, disclose):
    with tempfile.TemporaryDirectory() as tmp, http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        project = Path(tmp).resolve()
        path = project / ".verona/agents/private-path-canary.md"
        path.parent.mkdir(parents=True)
        path.write_text("---\ndescription: ' '\n---\nRead the greeting.")
        env = {
            "PATH": os.defpath,
            "HOME": str(project / "user"),
            "VERONA_HOME": str(project / "home"),
            "OPENAI_API_KEY": KEY,
            "OPENAI_BASE_URL": f"http://127.0.0.1:{server.server_port}/v1",
            "NO_PROXY": "127.0.0.1",
        }
        if opt_in:
            env["VERONA_LOG_PRIVATE"] = "1"
        server.requests = []
        thread = threading.Thread(target=server.serve_forever, args=(0.05,), daemon=True)
        thread.start()
        try:
            stderr = run_cli(binary, project, env)
        finally:
            server.shutdown()
            thread.join()
        if server.requests != [("/v1/responses", True, True)]:
            raise ValueError("expected one loopback request with the fixture key and question")
        check_warning(stderr, path, disclose)
        print(f"{binary}: warning verified, opt-in={opt_in}, disclosed={disclose}", flush=True)


def main():
    # Each argument is <binary>=<whether the opt-in discloses>.
    for argument in sys.argv[1:]:
        name, _, expected = argument.rpartition("=")
        binary = Path(name).absolute()
        disclose = {"private": False, "discloses": True}[expected]
        if disclose:
            probe(binary, opt_in=False, disclose=False)
        probe(binary, opt_in=True, disclose=disclose)


if __name__ == "__main__":
    main()

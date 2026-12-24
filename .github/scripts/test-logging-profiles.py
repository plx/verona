"""Check the CLI's resolved logging features and profile settings (#1075).

Use the exact artifacts of each frozen package build. A workspace feature
union or a hard-coded target directory could select a different binary.
"""

import argparse
import errno
import http.server
import json
import os
from pathlib import Path
import subprocess
import tempfile
import threading


ROOT = Path(__file__).resolve().parents[2]
POLICY = {"verona-cli", "verona-telemetry", "verona-log"}
REQUIRED = POLICY | {"verona-log-macros", "tracing"}


def executable(profile, messages, *, feature=False):
    development = profile == "dev"
    seen = set()
    binary = None
    for event in messages:
        if event["reason"] != "compiler-artifact" or "custom-build" in event["target"]["kind"]:
            continue
        manifest = Path(event["manifest_path"])
        package = manifest.parent.name
        features = set(event["features"])
        if event["target"]["name"] == "tracing":
            seen.add("tracing")
            if features & {"log", "log-always"}:
                raise ValueError(f"{profile}: {manifest}: reverse tracing to log bridge enabled")
            continue
        if manifest != ROOT / "crates" / package / "Cargo.toml":
            continue
        if "test-support" in features:
            raise ValueError(f"{profile}: {manifest}: test-support reached the CLI")
        if package not in REQUIRED:
            continue
        seen.add(package)
        expect = feature and package in POLICY
        if ("dev-disclosure" in features) != expect:
            raise ValueError(f"{profile}: {manifest}: expected dev-disclosure={expect}")
        flags = event["profile"]
        if flags["test"] or flags["debug_assertions"] != development:
            raise ValueError(f"{profile}: {manifest}: check debug-assertions and test settings in "
                             f"Cargo.toml and Cargo overrides. Got {flags}")
        if package == "verona-cli" and event["target"]["name"] == "verona":
            binary = event["executable"]
    if seen != REQUIRED or not binary:
        raise ValueError(f"{profile}: missing {sorted(REQUIRED - seen)} or verona executable")
    return Path(binary)


def check_bad_settings(messages):
    # Mutate one real release artifact at a time. A missing dependency or
    # an unrelated Cargo error is not evidence that the gate still works.
    cli = next(e for e in messages
               if e.get("target", {}).get("name") == "verona" and e.get("executable"))
    for reason, bad in [
        ("debug-assertions", dict(cli, profile=dict(cli["profile"], debug_assertions=True))),
        ("test-support", dict(cli, features=[*cli["features"], "test-support"])),
        ("dev-disclosure", dict(cli, features=[*cli["features"], "dev-disclosure"])),
    ]:
        try:
            executable("release", (bad if e is cli else e for e in messages))
        except ValueError as exc:
            if reason in str(exc):
                continue
            raise
        raise ValueError(f"release: accepted a CLI built with {reason} enabled")


def build(profile, *, feature=False):
    print(f"Checking {profile}, dev-disclosure={feature}", flush=True)
    args = [os.environ.get("CARGO", "cargo"), "build", "--frozen", "-p", "verona-cli",
            "--bin", "verona", "--profile", profile, "--message-format=json,json-render-diagnostics"]
    if feature:
        args.extend(["--features", "dev-disclosure"])
    output = subprocess.check_output(args, cwd=ROOT)
    events = list(map(json.loads, output.splitlines()))
    path = executable(profile, events, feature=feature)
    if profile == "release" and not feature:
        check_bad_settings(events)
    return path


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
        response = dict(id="resp_fixture", object="response", model=MODEL)
        message = dict(type="message", id="msg_fixture", role="assistant", status="completed",
                       content=[dict(type="output_text", text=ANSWER, annotations=[])])
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for index, (state, output) in enumerate([("created", []), ("completed", [message])]):
            status = "in_progress" if index == 0 else "completed"
            event = dict(type=f"response.{state}", sequence_number=index,
                         response=dict(response, status=status, output=output))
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
            env=env, cwd=project, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=writer,
            timeout=60,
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
        if (not records or records[0].get("level") != "WARN"
                or records[0].get("fields") != {"message": WARNING}):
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
    if (decoded.count(path.name) != int(disclose)
            or any(value in decoded for value in [KEY, QUESTION, ANSWER])):
        raise ValueError("fixture data appeared outside the permitted diagnostic field")


def probe(binary, *, opt_in, disclose):
    with tempfile.TemporaryDirectory() as tmp, \
            http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        project = Path(tmp).resolve()
        path = project / ".verona/agents/private-path-canary.md"
        path.parent.mkdir(parents=True)
        path.write_text("---\ndescription: ' '\n---\nRead the greeting.")
        env = dict(PATH=os.defpath, HOME=str(project / "user"), VERONA_HOME=str(project / "home"),
                   OPENAI_API_KEY=KEY, OPENAI_BASE_URL=f"http://127.0.0.1:{server.server_port}/v1",
                   NO_PROXY="127.0.0.1")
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


def check_profile(profile):
    try:
        featured = build(profile, feature=True)
        if profile == "dev":
            probe(featured, opt_in=False, disclose=False)
        probe(featured, opt_in=True, disclose=profile == "dev")
    finally:
        # Restore the ordinary binary in the caller's target directory.
        ordinary = build(profile)
    probe(ordinary, opt_in=True, disclose=False)


if __name__ == "__main__":
    profiles = ("dev", "release", "dist")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("profile", nargs="?", choices=profiles)
    selected = parser.parse_args().profile
    for name in [selected] if selected else profiles:
        check_profile(name)

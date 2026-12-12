"""Run the same disposable command with both #188 sandbox implementations."""

import argparse
import json
from pathlib import Path
import platform
import shutil
import socket
import subprocess
import tempfile

PROFILE = """
default_permissions = "comparison"

[permissions.comparison.filesystem]
":minimal" = "read"
{launcher} = "read"

[permissions.comparison.filesystem.":workspace_roots"]
"." = "write"

[permissions.comparison.network]
enabled = false
"""


def exercise(engine, fixture, codex):
    with tempfile.TemporaryDirectory() as temp, socket.socket() as listener:
        root = Path(temp).resolve()
        work = root / "work"
        sibling = root / "sibling"
        home = root / "home"
        for path in (work, sibling, home):
            path.mkdir()
        (sibling / "input").write_bytes(b"read control")
        # On Linux the installed helper re-executes the CLI under the policy.
        launcher = json.dumps(str(codex.resolve(strict=True)), ensure_ascii=False)
        (home / "config.toml").write_text(PROFILE.format(launcher=launcher))
        shutil.copy(fixture, work / "fixture")

        # A fresh listener for every invocation. Only the child connects, and
        # only to this loopback address. No host environment or config is used.
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        listener.settimeout(1)
        port = str(listener.getsockname()[1])
        env = {
            "HOME": str(home),
            "CODEX_HOME": str(home),
            "PATH": "/usr/bin:/bin",
            "TMPDIR": str(root / "tmp"),
        }
        (root / "tmp").mkdir()
        command = ["./fixture", "check", port]
        if engine == "nono":
            command = ["./fixture", "wrap", port]
        if engine == "codex":
            command = [codex, "sandbox", "-P", "comparison", "-C", work, "--", *command]
        completed = subprocess.run(
            command,
            cwd=work,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            text=True,
            check=True,
            timeout=30,
        )
        actual = completed.stdout.strip()
        print(f"{engine}: {actual}", flush=True)
        allowed = engine == "control"
        expected = {"root=ok read=allowed write=allowed tcp=allowed"}
        if not allowed:
            expected = {"root=ok read=denied write=denied tcp=denied"}
            if engine == "codex" and platform.system() == "Linux":
                expected.add("root=ok read=hidden write=hidden tcp=denied")
        if actual not in expected:
            raise RuntimeError(f"unexpected {engine} result")
        if (work / "inside").read_bytes() != b"ok":
            raise RuntimeError("the root write did not reach the host")
        if (sibling / "input").read_bytes() != b"read control":
            raise RuntimeError("the control file changed")
        output = sibling / "output"
        if output.exists() != allowed or (allowed and output.read_bytes() != b"ok"):
            raise RuntimeError("unexpected sibling write")
        if allowed:
            listener.accept()[0].close()
        else:
            listener.setblocking(False)
            try:
                client, _ = listener.accept()
            except BlockingIOError:
                return
            client.close()
            raise RuntimeError("unexpected connection")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--codex", default=shutil.which("codex"), type=Path)
    options = parser.parse_args()
    if not options.codex:
        parser.error("install Codex CLI or supply --codex PATH")
    print(platform.system(), platform.release(), platform.machine(), flush=True)
    for engine in ("control", "nono", "codex"):
        exercise(engine, options.fixture.resolve(strict=True), options.codex.absolute())


if __name__ == "__main__":
    main()

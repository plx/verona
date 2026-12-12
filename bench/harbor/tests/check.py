"""Run three deterministic tasks through the pinned Harbor CLI (#299)."""

import argparse
import json
import os
import shlex
import shutil
import sqlite3
import subprocess
import tarfile
from pathlib import Path
from tempfile import TemporaryDirectory

from fixture import CASES


def make_task(root: Path, name: str) -> None:
    instruction, _, output, expected = CASES[name]
    task = root / name
    environment = task / "environment"
    environment.mkdir(parents=True)
    (task / "instruction.md").write_text(instruction + "\n")
    (task / "task.toml").write_text(
        """schema_version = "1.4"

[environment]
cpus = 1
memory_mb = 1024

[agent]
timeout_sec = 120

[verifier]
timeout_sec = 30
"""
    )
    # Keep the disposable service on loopback without a proxy sidecar.
    (environment / "docker-compose.yaml").write_text(
        "services:\n  main:\n    network_mode: none\n"
    )
    shutil.copyfile(Path(__file__).with_name("fixture.py"), environment / "fixture.py")
    (environment / "Dockerfile").write_text(
        f"""FROM python:3.13.18-slim-bookworm
WORKDIR /workspace
RUN printf 'hello Verona\\n' > seed.txt
COPY fixture.py /fixture.py
ENTRYPOINT ["python", "/fixture.py", "{name}"]
"""
    )
    tests = task / "tests"
    tests.mkdir()
    verifier = tests / "test.sh"
    verifier.write_text(
        f"""#!/bin/sh
reward=0
if [ "$(cat /workspace/{output})" = {shlex.quote(expected)} ]; then
    reward=1
fi
echo "$reward" > /logs/verifier/reward.txt
"""
    )
    verifier.chmod(0o755)


def verify(path: Path) -> str:
    result = json.loads(path.read_text())
    name = result["task_name"]
    if result["exception_info"] is not None:
        raise RuntimeError(f"trial {name} failed, see {path}")
    assert result["verifier_result"]["rewards"]["reward"] == 1, path
    agent = result["agent_result"]
    steps = len(CASES[name][1])
    assert agent["n_input_tokens"] == 8 * (steps + 1)
    assert agent["n_output_tokens"] == 2 * (steps + 1)
    session = agent["metadata"]["session"]
    (journal,) = (path.parent / "agent").glob("journal-*.tar")
    assert journal.name == agent["metadata"]["journal"]
    assert journal.stat().st_mode & 0o077 == 0
    # Inspect only our synthetic fixture's database. Never unpack task paths.
    with tarfile.open(journal) as archive:
        (member,) = [
            m
            for m in archive
            if m.isfile() and m.name.endswith(f"/sessions/{session}.db")
        ]
        with TemporaryDirectory() as tmp:
            db = Path(tmp) / "trial.db"
            db.write_bytes(archive.extractfile(member).read())
            with sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True) as connection:
                events = connection.execute(
                    "SELECT kind FROM events WHERE session_id = ? ORDER BY seq",
                    (session,),
                ).fetchall()
            connection.close()
    assert events.count(("invocation.completed",)) == steps + 1, events
    assert events.count(("operation.completed",)) == steps, events
    print(
        f"{name} passed with {steps} completed tools and {len(events)} journal events"
    )
    return name


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--docker-plugins", type=Path, default=Path.home() / ".docker/cli-plugins"
    )
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    root = args.output.resolve()
    root.mkdir(mode=0o700, parents=True)
    (root / "home").mkdir(mode=0o700)
    # Some desktop runtimes install user-specific CLI plugins. Expose these
    # executables to the clean home without copying any Docker credentials.
    plugin_dir = root / "home/.docker/cli-plugins"
    plugin_dir.mkdir(parents=True)
    for name in ("docker-buildx", "docker-compose"):
        plugin = args.docker_plugins / name
        if plugin.is_file():
            (plugin_dir / name).symlink_to(plugin.resolve())
    tasks = root / "tasks"
    for name in CASES:
        make_task(tasks, name)
    # Use an empty home and a minimal environment. Never inherit provider
    # credentials or a remote Docker context from the caller.
    docker = os.environ.get("DOCKER_HOST", "unix:///var/run/docker.sock")
    if not docker.startswith("unix:///"):
        raise ValueError("fixture trials require a local Docker socket")
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(root / "home"),
        "PYTHONPATH": str(Path(__file__).resolve().parents[3]),
        "PYTHONDONTWRITEBYTECODE": "1",
        "HARBOR_TELEMETRY": "0",
        "LITELLM_LOCAL_MODEL_COST_MAP": "True",
        "DOCKER_HOST": docker,
        "NO_COLOR": "1",
    }
    subprocess.run(
        [
            "harbor",
            "run",
            "--path",
            str(tasks),
            "--env",
            "docker",
            "--job-name",
            "smoke",
            "--jobs-dir",
            str(root / "jobs"),
            "--n-concurrent",
            "1",
            "--quiet",
            "--delete",
            "--agent",
            "bench.harbor.adapter:Verona",
            "--model",
            "anthropic/claude-opus-5-5",
            "--agent-kwarg",
            f"binary={binary}",
            "--agent-kwarg",
            "permission_mode=accept-edits",
            "--agent-env",
            "ANTHROPIC_API_KEY=fixture-only-key",
            "--agent-env",
            "ANTHROPIC_BASE_URL=http://127.0.0.1:8080",
        ],
        cwd=root,
        env=env,
        check=True,
    )
    reports = (root / "jobs/smoke").glob("*/result.json")
    assert sorted(verify(report) for report in reports) == sorted(CASES)


if __name__ == "__main__":
    main()

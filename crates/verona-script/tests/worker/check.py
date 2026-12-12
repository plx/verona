"""Test script suspension with the pinned upstream Monty worker (#210)."""

import os
from pathlib import Path
import subprocess
import tempfile
import venv


def main():
    requirements = Path(__file__).with_name("requirements.txt").resolve()
    with tempfile.TemporaryDirectory(prefix="verona-monty-") as tmp:
        venv.EnvBuilder(with_pip=True).create(tmp)
        binary = Path(tmp) / "bin"
        subprocess.run(
            [
                str(binary / "python"), "-m", "pip", "--isolated", "install",
                "--disable-pip-version-check", "--no-input", "--no-deps",
                "--only-binary=:all:", "--require-hashes", "-r", str(requirements),
            ],
            check=True,
        )
        subprocess.run(
            ["cargo", "test", "--locked", "-p", "verona-script", "--tests",
             "--", "--ignored"],
            env={**os.environ, "VERONA_TEST_MONTY": str(binary / "monty")},
            check=True,
        )
        subprocess.run(
            ["cargo", "test", "--locked", "-p", "verona-core", "--lib",
             "scheduler::tests::scripts::", "--", "--ignored"],
            env={**os.environ, "VERONA_TEST_MONTY": str(binary / "monty")},
            check=True,
        )


if __name__ == "__main__":
    main()

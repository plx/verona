"""Run the Rust fixture corpus against an isolated, pinned skills-ref installation (#208)."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import venv


def main():
    if sys.version_info < (3, 11):
        raise SystemExit("Agent Skills conformance requires Python 3.11 or newer")
    requirements = Path(__file__).with_name("requirements.txt").resolve()
    with tempfile.TemporaryDirectory(prefix="verona-skills-ref-") as tmp:
        directory = Path(tmp) / "venv"
        venv.EnvBuilder(with_pip=True).create(directory)
        binary = directory / ("Scripts" if os.name == "nt" else "bin")
        python = binary / ("python.exe" if os.name == "nt" else "python")
        subprocess.run(
            [str(python), "-m", "pip", "install", "--disable-pip-version-check",
             "--no-input", "-r", str(requirements)],
            check=True,
        )
        reference = binary / ("skills-ref.exe" if os.name == "nt" else "skills-ref")
        subprocess.run(
            ["cargo", "test", "--locked", "-p", "verona-skills", "--test", "conformance",
             "matches_pinned_reference", "--", "--ignored", "--exact"],
            check=True,
            env={**os.environ, "VERONA_SKILLS_REF": str(reference)},
        )


if __name__ == "__main__":
    main()

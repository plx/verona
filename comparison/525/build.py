"""Build the two #525 test binaries without touching the working engine."""

import json
import os
import shutil
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "target" / "525"
REV = "0261c0888f33ab2eee27bf56910f56ae65d57de7"
ENGINE = Path("crates/verona-core/src/interrupt.rs")
ANCHOR = "            Action::Message(item, reply) => {"
# Stop admitting steering one phase early. During cleanup, dropping the
# message also drops its reply channel. Only the isolated test copy sees this.
EARLY_END = "            Action::Message(_, _) if self.interrupted => {},\n"


def build_host(source, name):
    cargo = [
        "cargo",
        "test",
        "--locked",
        "-p",
        "verona-core",
        "--test",
        "e2e",
        "--no-run",
        "--message-format=json",
    ]
    cache = ROOT / "target" if name == "fixed" else OUT / "mutant-build"
    env = dict(os.environ, CARGO_TARGET_DIR=str(cache))
    result = subprocess.run(
        cargo, check=False, cwd=source, env=env, text=True, stdout=subprocess.PIPE
    )
    executables = []
    for line in result.stdout.splitlines():
        if line.startswith("{"):
            message = json.loads(line)
            if message["reason"] == "compiler-message":
                print(message["message"]["rendered"])
            if message.get("executable") and message["target"]["name"] == "e2e":
                executables.append(message["executable"])
    result.check_returncode()
    (binary,) = executables
    shutil.copy2(binary, OUT / name)


def main():
    os.chdir(ROOT)
    OUT.mkdir(parents=True, exist_ok=True)
    os.environ.update(CARGO_INCREMENTAL="0", CARGO_PROFILE_DEV_DEBUG="0")
    for var in (
        "SUBQUADRATIC_API_TOKEN",
        "SUBQ_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
    ):
        os.environ.pop(var, None)
    tear = ROOT / "target" / "tear"
    if not tear.exists():
        subprocess.run(
            [
                "git",
                "clone",
                "--no-checkout",
                "https://github.com/anomalyco/tear",
                tear,
            ],
            check=True,
        )
        subprocess.run(["git", "checkout", "--detach", REV], cwd=tear, check=True)
    if (
        subprocess.check_output(
            ["git", "rev-parse", "HEAD"], text=True, cwd=tear
        ).strip()
        != REV
    ):
        raise RuntimeError("target/tear must be checked out at " + REV)
    subprocess.run(["git", "diff", "--quiet", "HEAD"], cwd=tear, check=True)
    subprocess.run(
        ["cargo", "build", "--locked", "-p", "tear-cli"],
        cwd=tear,
        check=True,
        env=dict(os.environ, CARGO_TARGET_DIR=str(tear / "target")),
    )
    build_host(ROOT, "fixed")
    files = subprocess.check_output(["git", "ls-files", "-z"], text=True).split("\0")
    with TemporaryDirectory(prefix="trial-", dir=OUT) as temp:
        copy = Path(temp)
        for filename in filter(None, files):
            dest = copy / filename
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / filename, dest)
        text = (copy / ENGINE).read_text()
        if text.count(ANCHOR) != 1:
            raise RuntimeError("unexpected production source")
        (copy / ENGINE).write_text(text.replace(ANCHOR, EARLY_END + ANCHOR))
        build_host(copy, "mutant")
        if text != ENGINE.read_text():
            raise RuntimeError("production source changed")


if __name__ == "__main__":
    main()

"""Run the five extra review cases in an isolated copy of one Inspector trial."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
CONFIG = {
    "tui-lipan": ("src/tests/boundary.rs", "61207a0e4b8032fa3c953c8ed2225c913f09838f"),
}


def stage(root, dest):
    origin = root / "experiments/inspector"
    choices = [k for k, (target, _) in CONFIG.items() if (origin / target).is_file()]
    if len(choices) != 1:
        raise SystemExit("Expected a Verona worktree with exactly one Inspector trial.")
    kind = choices[0]
    target, revision = CONFIG[kind]
    print(f"Preparing {kind}. Probes written for {revision}.", flush=True)
    copy = dest / "experiments/inspector"
    copy.mkdir(parents=True)
    if (root / "rust-toolchain.toml").is_file():
        shutil.copyfile(root / "rust-toolchain.toml", dest / "rust-toolchain.toml")
    paths = [origin / "Cargo.toml", origin / "Cargo.lock"]
    for subdir in ("src", "checks"):
        paths.extend((origin / subdir).rglob("*.rs"))
    for source in paths:
        out = copy / source.relative_to(origin)
        out.parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(source, out)
    packet = dest / "docs" / kind
    shutil.copytree(HERE / "inputs", packet / "inputs")
    (packet / "tools").mkdir()
    shutil.copyfile(HERE / "tools/check.py", packet / "tools/check.py")
    with (copy / target).open("a", encoding="utf-8") as f:
        f.write("\n" + (HERE / "probe.rs.inc").read_text(encoding="utf-8"))
    return copy


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("worktree", type=Path, help="root of a trusted Verona trial checkout")
    cli.add_argument("--offline", action="store_true", help="use Cargo's existing cache")
    args = cli.parse_args()
    with tempfile.TemporaryDirectory(prefix="verona-review-") as temp:
        dest = Path(temp)
        code = stage(args.worktree.resolve(strict=True), dest)
        env = dict(os.environ, CARGO_TARGET_DIR=str(dest / "target"))
        cmd = ["cargo", "test", "--locked", "--release"]
        if args.offline:
            cmd.append("--offline")
        cmd.extend(["review_pair_", "--", "--nocapture", "--test-threads=1"])
        return subprocess.run(cmd, cwd=code, env=env).returncode


if __name__ == "__main__":
    raise SystemExit(main())

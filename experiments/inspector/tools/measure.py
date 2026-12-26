"""Isolated build timings, five warm runs and three reversible fault probes (#144)."""
from contextlib import contextmanager
from hashlib import sha256
from pathlib import Path
from statistics import median
from tempfile import TemporaryDirectory
from time import perf_counter_ns
import argparse
import json
import os
import shutil
import subprocess

SOURCE = Path(__file__).resolve().parents[1]
PACKET = SOURCE.parents[1] / "docs/tui-lipan"
FOCUSED = ("test", "tests::interaction::")
FAULTS = [
    ("focus", "view.rs", 'let marker = if focus { " ▸ " } else { "   " };',
     'let marker = "   ";', "focus_marker_follows_tab", 'missing "▸ Settings"'),
    ("overlay", "client.rs", "d.cursor = cursor;",
     "d.cursor = cursor;\n                    s.browser.page_mut().select(cursor, 1);",
     "diagnostics_own_arrow_keys", "Down in Diagnostics moved Settings"),
    ("history", "fixture.rs", "self.states.partition_point(|state| state.from <= at) - 1",
     "self.states.partition_point(|state| state.from < at).saturating_sub(1)",
     "h3_atomic_transition", 'missing "R3"'),
]


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def fingerprints(root):
    files = [root / "Cargo.toml", root / "Cargo.lock", *sorted((root / "src").rglob("*.rs"))]
    return {str(p.relative_to(root)): sha256(p.read_bytes()).hexdigest() for p in files}


@contextmanager
def change(path, old, new):
    original = path.read_text(encoding="utf-8")
    require(original.count(old) == 1, f"ambiguous change in {path.name}")
    try:
        path.write_text(original.replace(old, new), encoding="utf-8")
        yield
    finally:
        path.write_text(original, encoding="utf-8")


def measure(root, target, out):
    env = dict(os.environ, CARGO_TARGET_DIR=str(target))
    reference = fingerprints(SOURCE)
    runs = {}
    report = dict(sources=reference, runs=runs, faults={})
    require(reference == fingerprints(root), "wrong working copy")

    def time_run(name, op, *args, expect=None):
        cmd = ["cargo", op, "--offline", "--locked", *args]
        start = perf_counter_ns()
        result = subprocess.run(cmd, env=env, cwd=root, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, text=True, encoding="utf-8")
        ms = (perf_counter_ns() - start) / 1_000_000
        require("VT_PRIVATE_" not in result.stdout, "private marker in test log")
        (out / (name + ".log")).write_text(result.stdout, encoding="utf-8")
        runs[name] = dict(ms=ms, command=cmd, exit=result.returncode)
        print(f"{name}   {ms:.2f} ms   exit {result.returncode}", flush=True)
        if expect:
            require(result.returncode == 101 and expect in result.stdout and
                    "test result: FAILED. 0 passed; 1 failed" in result.stdout,
                    "expected assertion was not detected, see " + name)
        else:
            require(result.returncode == 0, "unexpected failure in " + name)
            if op == "test":
                require("test result: ok. 0 passed" not in result.stdout, "empty test selection")
        return ms

    time_run("clean", "build")
    time_run("warm", "build")
    with change(root / "src/view.rs", '" Read only  "', '" Read-only  "'):
        time_run("label", "build")
    time_run("restore", "build")
    time_run("test-warmup", *FOCUSED)
    times = [time_run(f"focused-{n}", *FOCUSED) for n in range(1, 6)]
    report["focused_median_ms"] = median(times)
    for name, file, old, new, test, assertion in FAULTS:
        command = ("test", "tests::interaction::" + test, "--", "--exact")
        with change(root / "src" / file, old, new):
            time_run(name + "-fault", *command, expect=assertion)
        require(fingerprints(root) == reference, "restoration failed after " + name)
        time_run(name + "-clean", *command)
        report["faults"][name] = dict(file=file, original=old, mutation=new, diagnostic=assertion,
                                     test=test, restored=True)
    require(reference == fingerprints(SOURCE) == fingerprints(root), "source mismatch")
    (out / "measurement.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n",
                                          encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--target", required=True, type=Path)
    args = parser.parse_args()
    out, target = args.out.resolve(), args.target.resolve()
    for folder in (out, target):
        require(SOURCE not in folder.parents and PACKET not in folder.parents,
                "choose fresh paths outside the source and kit")
        folder.mkdir(parents=True)
    with TemporaryDirectory(prefix="lipan-measure-", dir=target.parent) as working:
        work = Path(working)
        root = work / "experiments/inspector"
        root.mkdir(parents=True)
        (work / "docs").mkdir()
        (work / "docs/tui-lipan").symlink_to(PACKET, target_is_directory=True)
        for name in ("Cargo.toml", "Cargo.lock"):
            shutil.copy2(SOURCE / name, root / name)
        shutil.copytree(SOURCE / "src", root / "src")
        measure(root, target, out)


if __name__ == "__main__":
    main()

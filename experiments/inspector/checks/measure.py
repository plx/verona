"""Measure a disposable, byte-identical checkout and seed faults one at a time (#144)."""
import argparse
import difflib
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time

SOURCE = Path(__file__).resolve().parents[1]
PACKET = SOURCE.parents[1] / "docs" / "ratatui"

# A source mutant is applied in the temporary copy only. Each failure must
# reach the intended assertion, not a compilation failure or another test.
FAULTS = [
    ("focus", "ui/mod.rs", 'if focus { "▸ " } else { "  " }', '"  "',
     "focus_marker_is_painted_independently_of_selected_row",
     "list keyboard focus needs a visible marker"),
    ("modal", "app/input.rs", "self.modal_key(key.code, host);",
     "if key.code == Down { self.move_region(Focus::List, Motion::Down); return false; }\n"
     "            self.modal_key(key.code, host);",
     "overlay_owns_arrows_and_pointer",
     "Down escaped Help and changed the underlying journal row"),
    ("history", "data.rs", "self.states.partition_point(|s| s.from <= n) - 1",
     "let n = if n == 15 { 14 } else { n };\n"
     "        self.states.partition_point(|s| s.from <= n) - 1",
     "h3_atomic_retry_and_unprojected_event",
     'missing "R3"'),
]


def sources(base):
    files = [base / "Cargo.toml", base / "Cargo.lock"]
    for subdir in ("src", "checks"):
        files.extend(p for p in (base / subdir).rglob("*") if p.is_file() and not p.name.startswith("."))
    return {str(p.relative_to(base)): hashlib.sha256(p.read_bytes()).hexdigest()
            for p in sorted(files)}


def run(out, work):
    package = work / "experiments" / "inspector"
    original = sources(SOURCE)
    (out / "code.json").write_text(json.dumps(original, indent=2) + "\n")
    for path in original:
        (package / path).parent.mkdir(exist_ok=True, parents=True)
        shutil.copyfile(SOURCE / path, package / path)
    shutil.copytree(PACKET / "inputs", work / "docs" / "ratatui" / "inputs")
    target = work / "target"
    assert not target.exists()
    env = dict(os.environ, CARGO_TARGET_DIR=str(target))
    for name in ("INSPECTOR_SEED", "INSPECTOR_EVIDENCE", "INSPECTOR_STRESS"):
        env.pop(name, None)
    times = {}

    def cargo(label, command, *args, failure=None):
        argv = ["cargo", command, "--manifest-path", "Cargo.toml", "--offline", "--locked", *args]
        before = time.perf_counter_ns()
        result = subprocess.run(argv, env=env, cwd=package, stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT, text=True, timeout=300)
        elapsed = (time.perf_counter_ns() - before) / 1e9
        print(f"{label:22} {elapsed:9.4f}s  exit {result.returncode}", flush=True)
        times[label] = dict(command=argv, seconds=elapsed, exit=result.returncode)
        assert "VT_PRIVATE_" not in result.stdout, "do not record a canary"
        (out / f"{label}.log").write_text(result.stdout)
        if failure is None:
            result.check_returncode()
        else:
            assert result.returncode == 101 and failure in result.stdout
            assert "0 passed; 1 failed" in result.stdout

    cargo("clean", "build")
    for i in range(1, 6):
        cargo(f"warm-{i}", "build")
    label = package / "src" / "ui" / "mod.rs"
    baseline = label.read_text()
    assert baseline.count("READ ONLY") == 1
    label.write_text(baseline.replace("READ ONLY", "READ-ONLY"))
    cargo("label-change", "build")
    label.write_text(baseline)
    cargo("label-restore", "build")
    cargo("focused-prime", "test", "checks::interaction::")
    for i in range(1, 6):
        cargo(f"focused-{i}", "test", "checks::interaction::")
    assert sources(package) == original
    for name, module, old, new, test, failure in FAULTS:
        path = package / "src" / module
        base = path.read_text()
        assert base.count(old) == 1, f"update {name} mutation point"
        changed = base.replace(old, new)
        (out / f"{name}.diff").write_text("".join(difflib.unified_diff(
            base.splitlines(True), changed.splitlines(True), f"src/{module}", f"src/{module}")))
        try:
            path.write_text(changed)
            cargo(f"{name}-fault", "test", f"checks::interaction::{test}", "--", "--exact",
                  failure=failure)
        finally:
            path.write_text(base)
        assert sources(package) == original
        cargo(f"{name}-restored", "test", f"checks::interaction::{test}", "--", "--exact")
    cargo("all-restored", "test")
    assert sources(package) == original == sources(SOURCE)
    (out / "results.json").write_text(json.dumps(times, indent=2) + "\n")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run with assertions enabled")
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    dest = args.out.resolve()
    if dest.is_relative_to(SOURCE) or dest.is_relative_to(PACKET):
        raise SystemExit("Choose a fresh directory outside the packet and source")
    dest.mkdir(exist_ok=False, parents=True)
    with tempfile.TemporaryDirectory(dir=dest) as scratch:
        run(dest, Path(scratch))

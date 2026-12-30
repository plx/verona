"""Measure offline consumer builds against native tracing (#1065)."""

import argparse
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from statistics import median
from time import perf_counter

HERE = Path(__file__).resolve().parents[1]
CARGO = os.environ.get("CARGO", "cargo")
SITES = {"cold": 1, "single": 1, "batch": 64}
CALLS = {
    "tracing": 'tracing::info!(attempt = n, path = "[REDACTED]", "attempt {n:03}");',
    "facade": 'facade::info!("attempt {n:03}", n; attempt = n, path = "synthetic");',
}


def prepare(root, case, workspace, tracing):
    # Use the workspace's exact tracing version and features in the native control.
    native = (
        f"version = {json.dumps(tracing['req'])}, features = {json.dumps(tracing['features'])}, "
        f"default-features = {json.dumps(tracing['uses_default_features'])}"
    )
    facade = f'package = "verona-log", path = {json.dumps(str(HERE), ensure_ascii=False)}'
    (root / "Cargo.toml").write_text(
        f"""
[workspace]
[package]
name = "compile-consumer"
version = "0.0.0"
edition = "2024"

[dependencies]
{case} = {{ {native if case == "tracing" else facade} }}

[profile.dev]
debug = false
incremental = false
""",
        encoding="utf-8",
    )
    bins = root / "src" / "bin"
    bins.mkdir(parents=True)
    for name, count in SITES.items():
        calls = (CALLS[case] + "\n") * count
        (bins / (name + ".rs")).write_text(
            "fn main() {\nlet n = std::hint::black_box(7_u64);\n" + calls + "}\n",
            encoding="utf-8",
        )
    shutil.copyfile(workspace / "Cargo.lock", root / "Cargo.lock")


def measure(case, workspace, tracing):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        prepare(root, case, workspace, tracing)
        args = ["--offline", "--manifest-path", root / "Cargo.toml"]
        # Let Cargo prune the copied lock and add the consumer before starting the timer.
        subprocess.run([CARGO, "tree", *args], check=True, stdout=subprocess.DEVNULL, cwd=HERE)
        sample = []
        for name in SITES:
            cmd = [
                CARGO,
                "build",
                *args,
                "--quiet",
                "--locked",
                "--jobs",
                "4",
                "--target-dir",
                root / "target",
                "--bin",
                name,
                "--message-format=json-render-diagnostics",
            ]
            start = perf_counter()
            build = subprocess.run(cmd, check=True, cwd=HERE, stdout=subprocess.PIPE, text=True)
            sample.append(perf_counter() - start)
            compiled = [
                item["target"]["name"]
                for item in map(json.loads, build.stdout.splitlines())
                if item["reason"] == "compiler-artifact" and not item["fresh"]
            ]
            if name not in compiled or (name == "cold") != (len(compiled) > 1):
                raise SystemExit(f"unexpected rebuild in {case}/{name}: {compiled}")
        return sample


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--samples", type=int, default=5)
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("--samples must be positive")
    metadata = json.loads(
        subprocess.check_output(
            [CARGO, "metadata", "--locked", "--offline", "--format-version=1", "--no-deps"], cwd=HERE
        )
    )
    log = next(p for p in metadata["packages"] if p["name"] == "verona-log")
    tracing = next(d for d in log["dependencies"] if d["name"] == "tracing")
    workspace = Path(metadata["workspace_root"])
    samples = {case: [] for case in CALLS}
    print("Build seconds", SITES)
    for trial in range(args.samples):
        for case in reversed(CALLS) if trial % 2 else CALLS:
            times = measure(case, workspace, tracing)
            samples[case].append(times)
            print(trial + 1, case, *times, flush=True)
    for case, values in samples.items():
        print("Median", case, *map(median, zip(*values)))


if __name__ == "__main__":
    main()

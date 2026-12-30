"""Check the logging features and profile settings of Cargo's CLI (#1075).

Release tags run this before cargo-dist packages a binary. On every change,
//bazel/tests checks the same properties of Bazel's builds.

Use the exact artifacts of each frozen package build. A workspace feature
union or a hard-coded target directory could select a different binary.
"""

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "bazel/tests"))
from logging_profiles_test import probe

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
            raise ValueError(
                f"{profile}: {manifest}: check debug-assertions and test settings in "
                f"Cargo.toml and Cargo overrides. Got {flags}"
            )
        if package == "verona-cli" and event["target"]["name"] == "verona":
            binary = event["executable"]
    if seen != REQUIRED or not binary:
        raise ValueError(f"{profile}: missing {sorted(REQUIRED - seen)} or verona executable")
    return Path(binary)


def check_bad_settings(messages):
    # Mutate one real release artifact at a time. A missing dependency or
    # an unrelated Cargo error is not evidence that the gate still works.
    cli = next(e for e in messages if e.get("target", {}).get("name") == "verona" and e.get("executable"))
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
    args = [
        os.environ.get("CARGO", "cargo"),
        "build",
        "--frozen",
        "-p",
        "verona-cli",
        "--bin",
        "verona",
        "--profile",
        profile,
        "--message-format=json,json-render-diagnostics",
    ]
    if feature:
        args.extend(["--features", "dev-disclosure"])
    output = subprocess.check_output(args, cwd=ROOT)
    events = list(map(json.loads, output.splitlines()))
    path = executable(profile, events, feature=feature)
    if profile == "release" and not feature:
        check_bad_settings(events)
    return path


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

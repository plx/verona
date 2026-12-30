"""Offline logging UI tests (#1059, #1061, #1062, #1063, #1065). Run via cargo test -p verona-log --test ui.

Uses only the Python 3.8+ standard library. A trailing //~ marks an expected
primary error on that line, with Rust's error code (or -) and message fragment.
Use --features http,model-ids,uuid on the outer test for the isolation matrix.
Use --all-features to include development rendering in a debug build.
"""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from itertools import combinations
from pathlib import Path

HERE = Path(__file__).resolve().parent
CRATE = HERE.parents[1]
CARGO = os.environ.get("CARGO", "cargo")
INTEGRATIONS = ("http", "model-ids", "uuid")
FOREIGN = ("http", "uuid", "serde_json", "url", "verona-model", "verona-types")
OBSERVERS = ("log", "tracing", "tracing-subscriber")
REASON = b"Only reviewed synthetic transport labels reach this branch"


def consumer_features(root, enabled):
    # Ask Cargo about the renamed consumer alone. The outer test binary
    # may legitimately enable every feature under inspection.
    # Two edges cover the consumer, facade and its direct dependencies.
    # In particular model-ids can reach uuid through verona-model one
    # level deeper without enabling the facade's own UUID implementation.
    cmd = [
        CARGO,
        "tree",
        "--offline",
        "--manifest-path",
        root / "Cargo.toml",
        "--edges",
        "normal,build",
        "--depth",
        "2",
        "--prefix",
        "none",
        "--format",
        "{p}|{f}|",
    ]
    if enabled:
        cmd.extend(["--features", ",".join(enabled)])
    graph = {}
    for line in subprocess.check_output(cmd, cwd=CRATE, text=True).splitlines():
        package, features, _ = line.rsplit("|", 2)
        graph.setdefault(package.split()[0], set()).update(filter(None, features.split(",")))
    forbidden = {
        "tracing": {"log", "log-always"},
        "verona-log": {"test-support", "dev-disclosure"},
        "verona-log-macros": {"test-support"},
    }
    missing = forbidden.keys() - graph.keys()
    if missing:
        raise SystemExit(f"logging consumer graph missing packages: {sorted(missing)}")
    active = graph["verona-log"].intersection(INTEGRATIONS)
    if active != set(enabled).intersection(INTEGRATIONS):
        raise SystemExit(f"consumer requested {enabled}, facade enabled {sorted(active)}")
    packages = {"http": "http", "model-ids": "verona-model", "uuid": "uuid"}
    expected = {packages[name] for name in active}
    actual = set(packages.values()).intersection(graph)
    if expected != actual:
        raise SystemExit(f"consumer requested {enabled}, expected {sorted(expected)}, got {sorted(actual)}")
    return {f"{name}/{flag}" for name in forbidden for flag in forbidden[name] & graph[name]}


def selections(integrations):
    for count in range(len(integrations) + 1):
        yield from combinations(integrations, count)


def check_features(root, integrations):
    for enabled in selections(integrations):
        unexpected = consumer_features(root, enabled)
        if unexpected:
            raise SystemExit(f"unexpected logging features with {enabled}: {sorted(unexpected)}")
    # Make sure Cargo actually reports the reverse bridge and the two
    # opt-ins. Never build or run the deliberately misconfigured graph.
    control = consumer_features(root, ["messages", "development", "tracing/log-always"])
    expected = {
        "tracing/log",
        "tracing/log-always",
        "verona-log/dev-disclosure",
        "verona-log/test-support",
        "verona-log-macros/test-support",
    }
    if control != expected:
        raise SystemExit(f"logging feature control expected {sorted(expected)}, saw {sorted(control)}")


def compile_cases(root, target, action, positive, negative, features):
    cases = [positive, *negative]
    expected = {}
    cmd = [
        CARGO,
        action,
        "--offline",
        "--message-format=json",
        "--keep-going",
        "--manifest-path",
        root / "Cargo.toml",
        "--target-dir",
        target,
    ]
    if features:
        cmd.extend(["--features", features])
    for name in cases:
        cmd.extend(["--bin", name])
        source = root / "src" / "bin" / (name + ".rs")
        for line, text in enumerate(source.read_text(encoding="utf-8").splitlines(), 1):
            if "//~" in text:
                expected[source.name, line] = text.split("//~")[1].strip().split(" ", 1)

    result = subprocess.run(cmd, cwd=CRATE, capture_output=True, text=True, check=False)
    errors = []
    direct = set()
    expanded = set()
    built = None
    for line in result.stdout.splitlines():
        event = json.loads(line)
        if event["reason"] == "compiler-artifact" and event["target"]["name"] == positive:
            built = event
        if event["reason"] != "compiler-message":
            continue
        diagnostic = event["message"]
        if diagnostic["level"] != "error":
            continue
        code = (diagnostic["code"] or {}).get("code", "-")
        primary = [span for span in diagnostic["spans"] if span["is_primary"]]
        want = None
        if len(primary) == 1 and event["target"]["name"] in cases:
            span = primary[0]
            while span.get("expansion"):
                span = span["expansion"]["span"]
            location = (Path(span["file_name"]).name, span["line_start"])
            signature = (location, code, diagnostic["message"])
            # A const target is rejected inside the generated anonymous
            # constant. Require the mapped user line, exact code and reason.
            const_target = code == "E0080" and expected.get(location) == ["E0080", "reserved for raw content"]
            if span is not primary[0] and not const_target:
                # rustc can repeat a failed bound inside generated formatting.
                # Require the exact same failure on the user-written line.
                expanded.add(signature)
                continue
            if signature in direct:
                continue
            direct.add(signature)
            want = expected.pop(location, None)
        if not want or code != want[0] or want[1] not in diagnostic["message"]:
            errors.append(f"expected {want}, got {diagnostic['rendered']}")
    if expanded - direct:
        errors.append(f"unexpected expansion errors: {expanded - direct}")
    if expected:
        errors.append(f"missing diagnostics: {expected}")
    if not built:
        errors.append("positive consumer failed to compile")
    if result.returncode != 101 or errors:
        raise SystemExit(f"cargo {action} {cases}: {result.stderr}\n" + "\n".join(errors))
    if built and action == "build":
        binary = Path(built["executable"])
        subprocess.run([binary], check=True)
        if REASON not in (root / "src" / "bin" / (positive + ".rs")).read_bytes():
            raise SystemExit("the positive consumer is missing the disclosure reason")
        if REASON in binary.read_bytes():
            raise SystemExit("the disclosure reason reached the optimized consumer")


def consumer_dependencies(metadata, names):
    # Reuse the workspace's local paths and version requirements. The copied
    # lock pins the foreign types to the exact same crates as the facade.
    dependencies = {
        dep["name"]: dep
        for package in metadata["packages"]
        if package["name"] in ("verona-log", "verona-types")
        for dep in package["dependencies"]
    }
    entries = []
    for name in names:
        dep = dependencies[name]
        key, value = ("path", dep["path"]) if "path" in dep else ("version", dep["req"])
        entries.append(f"{name} = {{ {key} = {json.dumps(value, ensure_ascii=False)}, optional = true }}")
    return "\n".join(entries)


def main():
    metadata = json.loads(
        subprocess.check_output(
            [CARGO, "metadata", "--format-version=1", "--no-deps", "--offline", "--locked"],
            cwd=CRATE,
        )
    )
    # A different Cargo lock from the outer test, even with a shared target dir.
    checkout = hashlib.sha256(os.fsencode(CRATE)).hexdigest()[:16]
    target = Path(metadata["target_directory"]) / ("verona-log-ui-" + checkout)
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        bins = root / "src" / "bin"
        bins.mkdir(parents=True)
        # These templates are inputs to a separate Cargo consumer. Vary
        # the alias with this checkout to catch any fixed expansion path.
        facade = "logging_" + checkout
        for template in HERE.glob("*.rs.in"):
            source = template.read_text(encoding="utf-8").replace("__FACADE__", facade)
            (bins / template.stem).write_text(source, encoding="utf-8")
        shutil.copyfile(HERE / "extension.rs", bins / "extension.rs")
        (bins / "support").mkdir()
        shutil.copyfile(HERE.parent / "support/observer.rs", bins / "support/observer.rs")
        shutil.copyfile(Path(metadata["workspace_root"]) / "Cargo.lock", root / "Cargo.lock")
        integrations = INTEGRATIONS if "--integrations" in sys.argv else ()
        foreign = FOREIGN if integrations else ()
        deps = consumer_dependencies(metadata, OBSERVERS + foreign)
        # Keep the renamed facade alone for emit, even with all outer features.
        observer = ["messages", *("dep:" + name for name in OBSERVERS)]
        fixtures = ["dep:" + name for name in foreign]
        forwarding = "\n".join(f'{name} = ["{facade}/{name}"]' for name in integrations)
        # Only optimize the downstream code, keeping the dependencies cached.
        (root / "Cargo.toml").write_text(
            f"""
[workspace]
[package]
name = "logging-consumer"
version = "0.0.0"
edition = "2024"

[dependencies]
{facade} = {{ package = "verona-log", path = {json.dumps(str(CRATE), ensure_ascii=False)} }}

{deps}

[features]
messages = ["{facade}/test-support"]
observer = {json.dumps(observer)}
fixtures = {json.dumps(fixtures)}
development = ["{facade}/dev-disclosure"]
{forwarding}

[profile.dev.package.logging-consumer]
opt-level = 2
debug = false
""",
            encoding="utf-8",
        )
        check_features(root, integrations)
        for action in ("check", "build"):
            compile_cases(root, target, action, "emit", ["no_support", "emitters", "verona", "spans"], None)
            compile_cases(
                root,
                target,
                action,
                "pass",
                [
                    "syntax",
                    "types",
                    "derive_syntax",
                    "derive_types",
                    "views",
                ],
                "messages",
            )
            if integrations:
                # An available type does not imply a Loggable implementation.
                # Check every missing integration next to the selected one.
                for enabled in selections(integrations):
                    rejected = ["excluded"]
                    for name in integrations:
                        if name not in enabled:
                            rejected.append("without_" + name.replace("-", "_"))
                    if "uuid" in enabled:
                        rejected.append("uuid_correlation")
                    active = ",".join(("fixtures", *enabled))
                    compile_cases(root, target, action, "integrations", rejected, active)
            features = ["observer"]
            if integrations:
                features.extend(["fixtures", *integrations])
            if "--development" in sys.argv:
                features.append("development")
            # Check forbidden views beside the observed view under the same features.
            compile_cases(root, target, action, "observe", ["views"], ",".join(features))


if __name__ == "__main__":
    main()
